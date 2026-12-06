use std::collections::HashMap;
use std::io;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::cancel::CancelToken;
use crate::error::FsError;
use crate::metrics::MetricsRegistry;
use crate::ops::dir::{
    directory_tree, format_directory_list, format_directory_list_with_sizes, get_file_info,
    list_directory,
};
use crate::ops::grep::{GrepOptions, grep_files};
use crate::ops::read::{
    ReadTextOptions, read_media_file, read_multiple_files, read_text_file,
};
use crate::ops::search::{SearchOptions, search_files};
use crate::ops::write::{EditOperation, create_directory, edit_file, move_file, write_file};
use crate::protocol::{
    CallToolResult, DEFAULT_PROTOCOL_VERSION, JsonRpcRequest, JsonRpcResponse, ToolContent,
    ToolDefinition,
};
use crate::sandbox::Sandbox;
use crate::transport::Transport;

pub struct McpServer {
    sandbox: Arc<Sandbox>,
    metrics: Arc<MetricsRegistry>,
    active_requests: Arc<Mutex<HashMap<String, CancelToken>>>,
}

impl McpServer {
    pub fn new(sandbox: Arc<Sandbox>, metrics: Arc<MetricsRegistry>) -> Self {
        Self {
            sandbox,
            metrics,
            active_requests: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn sandbox(&self) -> &Arc<Sandbox> {
        &self.sandbox
    }

    pub fn metrics(&self) -> &Arc<MetricsRegistry> {
        &self.metrics
    }

    /// Run the MCP server loop over the given transport until EOF.
    /// Tool calls execute concurrently on background worker threads so slow operations
    /// never block fast reads or `notifications/cancelled`.
    pub fn run<T: Transport>(&self, transport: T) -> io::Result<()> {
        let (mut reader, mut writer) = transport.split();
        let (out_tx, out_rx) = mpsc::channel::<String>();

        let writer_handle = thread::spawn(move || {
            while let Ok(msg) = out_rx.recv() {
                if writer.write_message(&msg).is_err() {
                    break;
                }
            }
        });

        let mut workers = Vec::new();

        while let Some(raw_msg) = reader.read_message()? {
            let req: JsonRpcRequest = match serde_json::from_str(&raw_msg) {
                Ok(r) => r,
                Err(err) => {
                    let resp = JsonRpcResponse::err(
                        Value::Null,
                        -32700,
                        format!("Parse error: {}", err),
                    );
                    let _ = out_tx.send(serde_json::to_string(&resp).unwrap_or_default());
                    continue;
                }
            };

            match req.method.as_str() {
                "initialize" => {
                    if let Some(id) = req.id {
                        let requested_version = req
                            .params
                            .as_ref()
                            .and_then(|p| p.get("protocolVersion"))
                            .and_then(|v| v.as_str())
                            .unwrap_or(DEFAULT_PROTOCOL_VERSION);

                        let result = json!({
                            "protocolVersion": requested_version,
                            "capabilities": {
                                "tools": {
                                    "listChanged": false
                                }
                            },
                            "serverInfo": {
                                "name": "mcp-filesystem-rs",
                                "version": env!("CARGO_PKG_VERSION")
                            }
                        });
                        send_response(&out_tx, JsonRpcResponse::ok(id, result));
                    }
                }
                "notifications/initialized" => {}
                "notifications/cancelled" => {
                    if let Some(req_id) = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("requestId"))
                        .map(id_key)
                    {
                        let guard = self
                            .active_requests
                            .lock()
                            .expect("active_requests mutex poisoned");
                        if let Some(token) = guard.get(&req_id) {
                            token.cancel();
                        }
                    }
                }
                "notifications/roots/list_changed" => {
                    // If the client supplies explicit roots directly in params, update immediately.
                    if let Some(roots_arr) = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("roots"))
                        .and_then(|r| r.as_array())
                    {
                        let uris: Vec<String> = roots_arr
                            .iter()
                            .filter_map(|item| item.get("uri").and_then(|u| u.as_str()))
                            .map(|s| s.to_string())
                            .collect();
                        if !uris.is_empty() {
                            let _ = self.sandbox.update_roots_from_uris(&uris);
                        }
                    }
                }
                "ping" => {
                    if let Some(id) = req.id {
                        send_response(&out_tx, JsonRpcResponse::ok(id, json!({})));
                    }
                }
                "tools/list" => {
                    if let Some(id) = req.id {
                        let result = json!({ "tools": tool_definitions() });
                        send_response(&out_tx, JsonRpcResponse::ok(id, result));
                    }
                }
                "tools/call" => {
                    let Some(id) = req.id else {
                        continue;
                    };
                    let key = id_key(&id);
                    let cancel = CancelToken::new();
                    {
                        let mut guard = self
                            .active_requests
                            .lock()
                            .expect("active_requests mutex poisoned");
                        guard.insert(key.clone(), cancel.clone());
                    }

                    let sandbox = Arc::clone(&self.sandbox);
                    let metrics = Arc::clone(&self.metrics);
                    let active = Arc::clone(&self.active_requests);
                    let tx = out_tx.clone();
                    let params = req.params.unwrap_or(Value::Null);

                    // Clean up finished worker handles periodically to avoid unbounded Vec growth
                    workers.retain(|h: &thread::JoinHandle<()>| !h.is_finished());

                    let handle = thread::spawn(move || {
                        let response = handle_tool_call(&sandbox, &metrics, id, params, &cancel);
                        {
                            let mut guard = active.lock().expect("active_requests mutex poisoned");
                            guard.remove(&key);
                        }
                        send_response(&tx, response);
                    });
                    workers.push(handle);
                }
                other => {
                    if let Some(id) = req.id {
                        send_response(
                            &out_tx,
                            JsonRpcResponse::err(id, -32601, format!("Method not found: {}", other)),
                        );
                    }
                }
            }
        }

        // Wait for any in-flight tool workers before closing the output channel
        for handle in workers {
            let _ = handle.join();
        }
        drop(out_tx);
        let _ = writer_handle.join();
        Ok(())
    }

    /// Directly invoke a tool programmatically (useful for benchmarks and library callers).
    pub fn call_tool_direct(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancelToken,
    ) -> CallToolResult {
        execute_tool(&self.sandbox, &self.metrics, name, arguments, cancel)
    }
}

fn send_response(tx: &mpsc::Sender<String>, resp: JsonRpcResponse) {
    if let Ok(json) = serde_json::to_string(&resp) {
        let _ = tx.send(json);
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{}", s),
        Value::Number(n) => format!("n:{}", n),
        other => other.to_string(),
    }
}

fn handle_tool_call(
    sandbox: &Sandbox,
    metrics: &MetricsRegistry,
    id: Value,
    params: Value,
    cancel: &CancelToken,
) -> JsonRpcResponse {
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return JsonRpcResponse::err(id, -32602, "Missing required parameter 'name'");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let call_result = execute_tool(sandbox, metrics, name, arguments, cancel);
    match serde_json::to_value(call_result) {
        Ok(val) => JsonRpcResponse::ok(id, val),
        Err(err) => JsonRpcResponse::err(id, -32603, format!("Serialization error: {}", err)),
    }
}

fn execute_tool(
    sandbox: &Sandbox,
    metrics: &MetricsRegistry,
    name: &str,
    arguments: Value,
    cancel: &CancelToken,
) -> CallToolResult {
    let start = Instant::now();
    let outcome = dispatch_tool(sandbox, metrics, name, arguments, cancel);
    let elapsed = start.elapsed();

    match outcome {
        Ok((result, bytes)) => {
            metrics.record(name, elapsed, bytes, false, false);
            result
        }
        Err(FsError::Cancelled) => {
            metrics.record(name, elapsed, 0, true, true);
            CallToolResult::error("Operation cancelled")
        }
        Err(err) => {
            metrics.record(name, elapsed, 0, true, false);
            CallToolResult::error(err.to_string())
        }
    }
}

fn dispatch_tool(
    sandbox: &Sandbox,
    metrics: &MetricsRegistry,
    name: &str,
    args: Value,
    cancel: &CancelToken,
) -> Result<(CallToolResult, u64), FsError> {
    match name {
        "read_text_file" | "read_file" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                head: Option<usize>,
                tail: Option<usize>,
                offset_line: Option<usize>,
                limit_lines: Option<usize>,
            }
            let a: Args = parse_args(args)?;
            let out = read_text_file(
                sandbox,
                &a.path,
                &ReadTextOptions {
                    head: a.head,
                    tail: a.tail,
                    offset_line: a.offset_line,
                    limit_lines: a.limit_lines,
                },
                cancel,
            )?;
            Ok((CallToolResult::text(out.content), out.bytes_read))
        }
        "read_media_file" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
            }
            let a: Args = parse_args(args)?;
            let out = read_media_file(sandbox, &a.path, cancel)?;
            let content = if out.mime_type.starts_with("audio/") {
                ToolContent::Audio {
                    data: out.data_base64,
                    mime_type: out.mime_type,
                }
            } else {
                ToolContent::Image {
                    data: out.data_base64,
                    mime_type: out.mime_type,
                }
            };
            Ok((
                CallToolResult {
                    content: vec![content],
                    is_error: None,
                },
                out.bytes_read,
            ))
        }
        "read_multiple_files" => {
            #[derive(Deserialize)]
            struct Args {
                paths: Vec<String>,
            }
            let a: Args = parse_args(args)?;
            let results = read_multiple_files(sandbox, &a.paths, cancel)?;
            let mut total_bytes = 0u64;
            let formatted: Vec<String> = results
                .into_iter()
                .map(|r| {
                    total_bytes += r.bytes_read;
                    match r.content {
                        Ok(body) => format!("{}:\n{}", r.path, body),
                        Err(e) => format!("{}: Error - {}", r.path, e),
                    }
                })
                .collect();
            Ok((CallToolResult::text(formatted.join("\n---\n")), total_bytes))
        }
        "write_file" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                content: String,
            }
            let a: Args = parse_args(args)?;
            let out = write_file(sandbox, &a.path, &a.content, cancel)?;
            Ok((
                CallToolResult::text(format!("Successfully wrote to {}", out.path.display())),
                out.bytes_written,
            ))
        }
        "edit_file" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                edits: Vec<EditOperation>,
                #[serde(rename = "dryRun", default)]
                dry_run: bool,
            }
            let a: Args = parse_args(args)?;
            let out = edit_file(sandbox, &a.path, &a.edits, a.dry_run, cancel)?;
            Ok((CallToolResult::text(out.diff), out.bytes_written))
        }
        "create_directory" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
            }
            let a: Args = parse_args(args)?;
            let created = create_directory(sandbox, &a.path, cancel)?;
            Ok((
                CallToolResult::text(format!(
                    "Successfully created directory {}",
                    created.display()
                )),
                0,
            ))
        }
        "list_directory" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
            }
            let a: Args = parse_args(args)?;
            let entries = list_directory(sandbox, &a.path, cancel)?;
            let text = format_directory_list(&entries);
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        "list_directory_with_sizes" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                #[serde(rename = "sortBy", default = "default_sort_by")]
                sort_by: String,
            }
            fn default_sort_by() -> String {
                "name".to_string()
            }
            let a: Args = parse_args(args)?;
            let entries = list_directory(sandbox, &a.path, cancel)?;
            let text = format_directory_list_with_sizes(&entries, &a.sort_by);
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        "directory_tree" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                #[serde(rename = "excludePatterns", default)]
                exclude_patterns: Vec<String>,
                #[serde(rename = "maxDepth", default = "default_max_depth")]
                max_depth: usize,
                #[serde(rename = "maxEntries", default = "default_max_entries")]
                max_entries: usize,
            }
            fn default_max_depth() -> usize {
                10
            }
            fn default_max_entries() -> usize {
                1000
            }
            let a: Args = parse_args(args)?;
            let tree = directory_tree(
                sandbox,
                &a.path,
                &a.exclude_patterns,
                a.max_depth,
                a.max_entries,
                cancel,
            )?;
            let text = serde_json::to_string_pretty(&tree.entries)
                .map_err(|e| FsError::InvalidInput(e.to_string()))?;
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        "move_file" => {
            #[derive(Deserialize)]
            struct Args {
                source: String,
                destination: String,
            }
            let a: Args = parse_args(args)?;
            let (src, dst) = move_file(sandbox, &a.source, &a.destination, cancel)?;
            Ok((
                CallToolResult::text(format!(
                    "Successfully moved {} to {}",
                    src.display(),
                    dst.display()
                )),
                0,
            ))
        }
        "search_files" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                pattern: String,
                #[serde(rename = "excludePatterns", default)]
                exclude_patterns: Vec<String>,
                #[serde(rename = "respectGitignore", default = "default_true")]
                respect_gitignore: bool,
                #[serde(rename = "includeHidden", default)]
                include_hidden: bool,
                #[serde(rename = "maxResults", default = "default_max_results")]
                max_results: usize,
            }
            fn default_true() -> bool {
                true
            }
            fn default_max_results() -> usize {
                500
            }
            let a: Args = parse_args(args)?;
            let out = search_files(
                sandbox,
                &a.path,
                &SearchOptions {
                    pattern: a.pattern,
                    exclude_patterns: a.exclude_patterns,
                    respect_gitignore: a.respect_gitignore,
                    include_hidden: a.include_hidden,
                    max_results: a.max_results,
                },
                cancel,
            )?;
            let text = if out.matches.is_empty() {
                "No matches found".to_string()
            } else if out.truncated {
                format!(
                    "{}\n\n[Truncated at {} results; scanned {} entries]",
                    out.matches.join("\n"),
                    out.matches.len(),
                    out.total_scanned
                )
            } else {
                out.matches.join("\n")
            };
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        "grep_files" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                query: String,
                #[serde(rename = "fixedStrings", default)]
                fixed_strings: bool,
                #[serde(rename = "caseInsensitive", default)]
                case_insensitive: bool,
                #[serde(rename = "includePattern", default)]
                include_pattern: Option<String>,
                #[serde(rename = "excludePatterns", default)]
                exclude_patterns: Vec<String>,
                #[serde(rename = "respectGitignore", default = "default_true")]
                respect_gitignore: bool,
                #[serde(rename = "includeHidden", default)]
                include_hidden: bool,
                #[serde(rename = "contextLines", default)]
                context_lines: usize,
                #[serde(rename = "maxMatches", default = "default_max_matches")]
                max_matches: usize,
            }
            fn default_true() -> bool {
                true
            }
            fn default_max_matches() -> usize {
                200
            }
            let a: Args = parse_args(args)?;
            let out = grep_files(
                sandbox,
                &a.path,
                &GrepOptions {
                    query: a.query,
                    fixed_strings: a.fixed_strings,
                    case_insensitive: a.case_insensitive,
                    include_pattern: a.include_pattern,
                    exclude_patterns: a.exclude_patterns,
                    respect_gitignore: a.respect_gitignore,
                    include_hidden: a.include_hidden,
                    context_lines: a.context_lines,
                    max_matches: a.max_matches,
                },
                cancel,
            )?;
            let text = serde_json::to_string_pretty(&out)
                .map_err(|e| FsError::InvalidInput(e.to_string()))?;
            Ok((CallToolResult::text(text), out.bytes_scanned))
        }
        "get_file_info" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
            }
            let a: Args = parse_args(args)?;
            let info = get_file_info(sandbox, &a.path, cancel)?;
            let text = serde_json::to_string_pretty(&info)
                .map_err(|e| FsError::InvalidInput(e.to_string()))?;
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        "list_allowed_directories" => {
            let dirs: Vec<String> = sandbox
                .allowed_directories()
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let text = format!("Allowed directories:\n{}", dirs.join("\n"));
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        "get_metrics" => {
            let report = metrics.snapshot();
            let text = serde_json::to_string_pretty(&report)
                .map_err(|e| FsError::InvalidInput(e.to_string()))?;
            let bytes = text.len() as u64;
            Ok((CallToolResult::text(text), bytes))
        }
        unknown => Err(FsError::InvalidInput(format!(
            "Unknown tool: '{}'",
            unknown
        ))),
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, FsError> {
    serde_json::from_value(value).map_err(|e| FsError::InvalidInput(format!("Invalid arguments: {}", e)))
}

pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_text_file",
            description: "Read contents of a text file inside allowed directories. Supports optional 'head', 'tail' (backwards chunked), or 1-indexed line range ('offset_line'/'limit_lines').",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "head": { "type": "integer", "minimum": 0, "description": "Read only the first N lines" },
                    "tail": { "type": "integer", "minimum": 0, "description": "Read only the last N lines" },
                    "offset_line": { "type": "integer", "minimum": 1, "description": "1-indexed start line" },
                    "limit_lines": { "type": "integer", "minimum": 0, "description": "Max lines to read from offset_line" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "read_file",
            description: "Alias for read_text_file for backwards compatibility with older MCP clients.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "head": { "type": "integer", "minimum": 0 },
                    "tail": { "type": "integer", "minimum": 0 }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "read_media_file",
            description: "Read an image, audio, or binary file and return base64 data with detected MIME type.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "read_multiple_files",
            description: "Read the contents of multiple text files simultaneously. Failed reads report per-file errors without aborting the batch.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["paths"]
            }),
        },
        ToolDefinition {
            name: "write_file",
            description: "Atomically create or overwrite a file (temp file + sync + rename) inside an allowed writable directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        },
        ToolDefinition {
            name: "edit_file",
            description: "Make selective line-based edits to a text file with exact and whitespace-normalized matching, returning a git-style unified diff.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": { "type": "string" },
                                "newText": { "type": "string" }
                            },
                            "required": ["oldText", "newText"]
                        }
                    },
                    "dryRun": { "type": "boolean", "default": false }
                },
                "required": ["path", "edits"]
            }),
        },
        ToolDefinition {
            name: "create_directory",
            description: "Create a directory (and any missing parent directories) inside an allowed writable directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "list_directory",
            description: "List files and subdirectories in a directory with [FILE]/[DIR] prefixes.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "list_directory_with_sizes",
            description: "List directory contents with human-readable file sizes and summary totals, sorted by name or size.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sortBy": { "type": "string", "enum": ["name", "size"], "default": "name" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "directory_tree",
            description: "Return a bounded recursive JSON tree of files and directories with optional glob exclusions.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "excludePatterns": { "type": "array", "items": { "type": "string" }, "default": [] },
                    "maxDepth": { "type": "integer", "minimum": 1, "default": 10 },
                    "maxEntries": { "type": "integer", "minimum": 1, "default": 1000 }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "move_file",
            description: "Move or rename a file or directory within allowed writable directories.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "source": { "type": "string" },
                    "destination": { "type": "string" }
                },
                "required": ["source", "destination"]
            }),
        },
        ToolDefinition {
            name: "search_files",
            description: "Parallel, .gitignore-aware file search using compiled DFA glob matching inside allowed directories.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "pattern": { "type": "string" },
                    "excludePatterns": { "type": "array", "items": { "type": "string" }, "default": [] },
                    "respectGitignore": { "type": "boolean", "default": true },
                    "includeHidden": { "type": "boolean", "default": false },
                    "maxResults": { "type": "integer", "minimum": 1, "default": 500 }
                },
                "required": ["path", "pattern"]
            }),
        },
        ToolDefinition {
            name: "grep_files",
            description: "Parallel ripgrep-style content search across files (regex or fixed string), automatically skipping binary files and honoring .gitignore.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "query": { "type": "string" },
                    "fixedStrings": { "type": "boolean", "default": false },
                    "caseInsensitive": { "type": "boolean", "default": false },
                    "includePattern": { "type": "string" },
                    "excludePatterns": { "type": "array", "items": { "type": "string" }, "default": [] },
                    "respectGitignore": { "type": "boolean", "default": true },
                    "includeHidden": { "type": "boolean", "default": false },
                    "contextLines": { "type": "integer", "minimum": 0, "default": 0 },
                    "maxMatches": { "type": "integer", "minimum": 1, "default": 200 }
                },
                "required": ["path", "query"]
            }),
        },
        ToolDefinition {
            name: "get_file_info",
            description: "Retrieve detailed file or directory metadata (size, ISO-8601 timestamps, type, octal permissions).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "list_allowed_directories",
            description: "List all root directories currently exposed by the capability sandbox.",
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolDefinition {
            name: "get_metrics",
            description: "Return live per-tool latency telemetry (p50/p95/p99/avg ms, call counts, errors, bytes processed) and server uptime.",
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
    ]
}
