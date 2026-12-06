use std::fs;
use std::sync::Arc;
use std::thread;

use serde_json::{Value, json};
use tempfile::TempDir;

use mcp_filesystem_rs::cancel::CancelToken;
use mcp_filesystem_rs::metrics::MetricsRegistry;
use mcp_filesystem_rs::sandbox::{RootConfig, Sandbox};
use mcp_filesystem_rs::server::McpServer;
use mcp_filesystem_rs::transport::ChannelTransport;

fn make_server(dir: &TempDir, read_only: bool) -> McpServer {
    let sandbox = Arc::new(
        Sandbox::new(
            vec![RootConfig {
                path: dir.path().to_path_buf(),
                read_only,
            }],
            read_only,
            None,
        )
        .expect("sandbox init"),
    );
    let metrics = Arc::new(MetricsRegistry::new(false));
    McpServer::new(sandbox, metrics)
}

fn call_ok(server: &McpServer, tool: &str, args: Value) -> String {
    let res = server.call_tool_direct(tool, args, &CancelToken::new());
    assert!(
        res.is_error.is_none(),
        "expected tool '{}' to succeed, got: {:?}",
        tool,
        res
    );
    match &res.content[0] {
        mcp_filesystem_rs::protocol::ToolContent::Text { text } => text.clone(),
        other => panic!("unexpected content variant: {:?}", other),
    }
}

fn call_err(server: &McpServer, tool: &str, args: Value) -> String {
    let res = server.call_tool_direct(tool, args, &CancelToken::new());
    assert_eq!(
        res.is_error,
        Some(true),
        "expected tool '{}' to error, got: {:?}",
        tool,
        res
    );
    match &res.content[0] {
        mcp_filesystem_rs::protocol::ToolContent::Text { text } => text.clone(),
        other => panic!("unexpected content variant: {:?}", other),
    }
}

#[test]
fn test_read_write_edit_head_tail_and_range() {
    let tmp = TempDir::new().unwrap();
    let server = make_server(&tmp, false);
    let file_path = tmp.path().join("sample.txt");
    let file_str = file_path.to_string_lossy().into_owned();

    let lines: Vec<String> = (1..=50).map(|i| format!("line-{:02}: hello world", i)).collect();
    let content = lines.join("\n") + "\n";

    call_ok(
        &server,
        "write_file",
        json!({ "path": file_str, "content": content }),
    );

    // Full read
    let full = call_ok(&server, "read_text_file", json!({ "path": file_str }));
    assert_eq!(full, content);

    // Head read
    let head = call_ok(&server, "read_text_file", json!({ "path": file_str, "head": 3 }));
    assert_eq!(head, "line-01: hello world\nline-02: hello world\nline-03: hello world");

    // Tail read
    let tail = call_ok(&server, "read_text_file", json!({ "path": file_str, "tail": 2 }));
    assert_eq!(tail, "line-49: hello world\nline-50: hello world");

    // Range read (1-indexed)
    let range = call_ok(
        &server,
        "read_text_file",
        json!({ "path": file_str, "offset_line": 10, "limit_lines": 2 }),
    );
    assert_eq!(range, "line-10: hello world\nline-11: hello world");

    // Edit dryRun does not modify disk
    let dry_diff = call_ok(
        &server,
        "edit_file",
        json!({
            "path": file_str,
            "edits": [{ "oldText": "line-01: hello world", "newText": "line-01: edited" }],
            "dryRun": true
        }),
    );
    assert!(dry_diff.contains("-line-01: hello world"));
    assert!(dry_diff.contains("+line-01: edited"));
    assert_eq!(
        call_ok(&server, "read_text_file", json!({ "path": file_str, "head": 1 })),
        "line-01: hello world"
    );

    // Real edit persists atomically
    let diff = call_ok(
        &server,
        "edit_file",
        json!({
            "path": file_str,
            "edits": [{ "oldText": "line-01: hello world", "newText": "line-01: edited" }],
            "dryRun": false
        }),
    );
    assert!(diff.contains("+line-01: edited"));
    assert_eq!(
        call_ok(&server, "read_text_file", json!({ "path": file_str, "head": 1 })),
        "line-01: edited"
    );
}

#[test]
fn test_media_and_multiple_files() {
    let tmp = TempDir::new().unwrap();
    let server = make_server(&tmp, false);

    let png_path = tmp.path().join("pixel.png");
    let png_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    fs::write(&png_path, &png_bytes).unwrap();

    let media_res = server.call_tool_direct(
        "read_media_file",
        json!({ "path": png_path.to_string_lossy() }),
        &CancelToken::new(),
    );
    assert!(media_res.is_error.is_none());
    match &media_res.content[0] {
        mcp_filesystem_rs::protocol::ToolContent::Image { data, mime_type } => {
            assert_eq!(mime_type, "image/png");
            assert!(!data.is_empty());
        }
        other => panic!("expected image content, got {:?}", other),
    }

    let a_path = tmp.path().join("a.txt");
    let missing_path = tmp.path().join("missing.txt");
    fs::write(&a_path, "alpha").unwrap();

    let batch = call_ok(
        &server,
        "read_multiple_files",
        json!({ "paths": [a_path.to_string_lossy(), missing_path.to_string_lossy()] }),
    );
    assert!(batch.contains("alpha"));
    assert!(batch.contains("Error -"));
}

#[test]
fn test_sandbox_blocks_traversal_and_symlink_escapes() {
    let allowed = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "TOP_SECRET_VALUE").unwrap();

    // Symlink inside allowed dir pointing outside
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, allowed.path().join("escape_link.txt")).unwrap();

    let server = make_server(&allowed, false);

    // Direct outside access blocked
    let err1 = call_err(
        &server,
        "read_text_file",
        json!({ "path": secret.to_string_lossy() }),
    );
    assert!(err1.contains("Access denied"));

    // Lexical traversal blocked
    let traversal = format!("{}/../{}", allowed.path().display(), outside.path().file_name().unwrap().to_string_lossy());
    let err2 = call_err(&server, "list_directory", json!({ "path": traversal }));
    assert!(err2.contains("Access denied"));

    // Symlink escape blocked by cap-std kernel capability handle
    #[cfg(unix)]
    {
        let link_path = allowed.path().join("escape_link.txt");
        let err3 = call_err(
            &server,
            "read_text_file",
            json!({ "path": link_path.to_string_lossy() }),
        );
        assert!(err3.contains("Access denied"), "expected Access denied, got: {}", err3);

        // grep_files must also never leak symlinked outside files
        let grep_out = call_ok(
            &server,
            "grep_files",
            json!({ "path": allowed.path().to_string_lossy(), "query": "TOP_SECRET_VALUE" }),
        );
        assert!(!grep_out.contains("TOP_SECRET_VALUE"));
    }
}

#[test]
fn test_read_only_mode_blocks_writes() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("readme.txt"), "hello").unwrap();
    let server = make_server(&tmp, true);

    assert_eq!(
        call_ok(
            &server,
            "read_text_file",
            json!({ "path": tmp.path().join("readme.txt").to_string_lossy() })
        ),
        "hello"
    );

    let err = call_err(
        &server,
        "write_file",
        json!({
            "path": tmp.path().join("new.txt").to_string_lossy(),
            "content": "nope"
        }),
    );
    assert!(err.contains("Read-only mode"));
}

#[test]
fn test_directory_search_grep_and_move() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/utils")).unwrap();
    fs::create_dir_all(root.join("ignored_dir")).unwrap();
    // Initialize .git so ignore crate recognizes .gitignore cleanly
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".gitignore"), "ignored_dir/\n").unwrap();

    fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    let target = compute_value(42);\n    println!(\"{}\", target);\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/utils/math.rs"),
        "pub fn compute_value(x: i32) -> i32 {\n    x * 2\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("ignored_dir/skip.rs"),
        "fn compute_value() {}\n",
    )
    .unwrap();
    // Binary file containing NUL bytes should be skipped by grep
    fs::write(root.join("src/blob.bin"), b"compute_value\0\0\x01\x02").unwrap();

    let server = make_server(&tmp, false);

    // search_files honors .gitignore
    let search = call_ok(
        &server,
        "search_files",
        json!({
            "path": root.to_string_lossy(),
            "pattern": "*.rs"
        }),
    );
    assert!(search.contains("main.rs"));
    assert!(search.contains("math.rs"));
    assert!(!search.contains("skip.rs"));

    // grep_files finds matches with context lines, ignores binary & gitignored files
    let grep_json = call_ok(
        &server,
        "grep_files",
        json!({
            "path": root.to_string_lossy(),
            "query": "compute_value",
            "contextLines": 1
        }),
    );
    let grep_val: Value = serde_json::from_str(&grep_json).unwrap();
    let matches = grep_val["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert!(!grep_json.contains("skip.rs"));
    assert!(!grep_json.contains("blob.bin"));

    // directory_tree with excludePatterns
    let tree_json = call_ok(
        &server,
        "directory_tree",
        json!({
            "path": root.to_string_lossy(),
            "excludePatterns": ["ignored_dir", ".git"]
        }),
    );
    assert!(tree_json.contains("\"name\": \"src\""));
    assert!(!tree_json.contains("ignored_dir"));

    // create_directory & move_file
    call_ok(
        &server,
        "create_directory",
        json!({ "path": root.join("archive").to_string_lossy() }),
    );
    call_ok(
        &server,
        "move_file",
        json!({
            "source": root.join("src/blob.bin").to_string_lossy(),
            "destination": root.join("archive/blob.bin").to_string_lossy()
        }),
    );
    assert!(root.join("archive/blob.bin").exists());
    assert!(!root.join("src/blob.bin").exists());

    // get_metrics reports recorded latency stats
    let metrics_json = call_ok(&server, "get_metrics", json!({}));
    let metrics_val: Value = serde_json::from_str(&metrics_json).unwrap();
    assert!(metrics_val["total_calls"].as_u64().unwrap() >= 5);
    assert!(metrics_val["tools"]["grep_files"]["calls"].as_u64().unwrap() == 1);
}

#[test]
fn test_jsonrpc_protocol_over_channel_transport() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("hello.txt"), "from channel transport").unwrap();

    let server = Arc::new(make_server(&tmp, false));
    let (transport, client) = ChannelTransport::pair();

    let server_clone = Arc::clone(&server);
    let handle = thread::spawn(move || {
        server_clone.run(transport).unwrap();
    });

    // 1. initialize
    client
        .tx
        .send(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2024-11-05" }
            })
            .to_string(),
        )
        .unwrap();
    let init_resp: Value = serde_json::from_str(&client.rx.recv().unwrap()).unwrap();
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "mcp-filesystem-rs");

    // 2. tools/list
    client
        .tx
        .send(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            })
            .to_string(),
        )
        .unwrap();
    let list_resp: Value = serde_json::from_str(&client.rx.recv().unwrap()).unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert!(tools.len() >= 15);

    // 3. tools/call read_text_file
    client
        .tx
        .send(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "read_text_file",
                    "arguments": {
                        "path": tmp.path().join("hello.txt").to_string_lossy()
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    let call_resp: Value = serde_json::from_str(&client.rx.recv().unwrap()).unwrap();
    assert_eq!(call_resp["id"], 3);
    assert_eq!(
        call_resp["result"]["content"][0]["text"],
        "from channel transport"
    );

    // Close client sender to shut down server cleanly
    drop(client.tx);
    handle.join().unwrap();
}

#[test]
fn test_cancellation_token_aborts_immediately() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("a.txt"), "abc").unwrap();
    let server = make_server(&tmp, false);

    let token = CancelToken::new();
    token.cancel();

    let res = server.call_tool_direct(
        "read_text_file",
        json!({ "path": tmp.path().join("a.txt").to_string_lossy() }),
        &token,
    );
    assert_eq!(res.is_error, Some(true));
}
