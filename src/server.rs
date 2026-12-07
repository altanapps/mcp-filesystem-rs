use std::collections::HashMap;
use std::io;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::cancel::CancelToken;
use crate::error::FsError;
use crate::metrics::MetricsRegistry;
use crate::ops::dir::{
    directory_tree, format_directory_list, format_directory_list_with_sizes, format_file_info,
    get_file_info, list_directory,
};
use crate::ops::grep::{GrepOptions, grep_files};
use crate::ops::read::{ReadTextOptions, read_media_file, read_multiple_files, read_text_file};
use crate::ops::search::{SearchOptions, search_files};
use crate::ops::write::{
    EditOperation, append_file, copy_file, create_directory, edit_file, move_file, write_file,
};
use crate::protocol::{
    CallToolResult, DEFAULT_PROTOCOL_VERSION, EmbeddedBlobResource, JSON_SCHEMA_2020_12,
    JsonRpcMessage, JsonRpcResponse, JsonRpcServerRequest, ToolAnnotations, ToolContent,
    ToolDefinition,
};
use crate::resources::{handle_read_resource, list_resource_templates, list_resources};
use crate::sandbox::Sandbox;
use crate::transport::Transport;

/// Tracks pending server-initiated `roots/list` refreshes so in-flight tool/resource calls
/// wait for the newest roots list before validating paths.
struct RootsSyncState {
    generation: u64,
    pending_request_id: Option<String>,
    pending_generation: Option<u64>,
    roots_in_force: bool,
}

struct RootsBarrier {
    state: Mutex<RootsSyncState>,
    condvar: Condvar,
}

impl RootsBarrier {
    fn new() -> Self {
        Self {
            state: Mutex::new(RootsSyncState {
                generation: 0,
                pending_request_id: None,
                pending_generation: None,
                roots_in_force: false,
            }),
            condvar: Condvar::new(),
        }
    }

    fn begin_refresh(&self) -> String {
        let mut st = self.state.lock().expect("roots barrier mutex poisoned");
        st.generation += 1;
        let generation = st.generation;
        let req_id = format!("roots-{}", generation);
        st.pending_request_id = Some(req_id.clone());
        st.pending_generation = Some(generation);
        req_id
    }

    fn try_complete_response(&self, msg: &JsonRpcMessage, sandbox: &Sandbox) -> bool {
        let Some(ref id_val) = msg.id else {
            return false;
        };
        let Some(id_str) = id_val.as_str() else {
            return false;
        };
        if !id_str.starts_with("roots-") {
            return false;
        }

        let mut st = self.state.lock().expect("roots barrier mutex poisoned");
        let is_current = st.pending_request_id.as_deref() == Some(id_str);
        if is_current {
            if msg.error.is_none()
                && let Some(roots_arr) = msg
                    .result
                    .as_ref()
                    .and_then(|r| r.get("roots"))
                    .and_then(|v| v.as_array())
            {
                let uris: Vec<String> = roots_arr
                    .iter()
                    .filter_map(|item| item.get("uri").and_then(|u| u.as_str()))
                    .map(|s| s.to_string())
                    .collect();
                let allow_empty = st.roots_in_force;
                if let Ok(applied) = sandbox.update_roots_from_uris(&uris, allow_empty)
                    && (!applied.is_empty() || allow_empty)
                {
                    st.roots_in_force = true;
                }
            }
            st.pending_request_id = None;
            st.pending_generation = None;
            self.condvar.notify_all();
        }
        true
    }

    fn wait_settled(&self) {
        let mut st = self.state.lock().expect("roots barrier mutex poisoned");
        let deadline = Instant::now() + Duration::from_secs(5);
        while st.pending_request_id.is_some() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                st.pending_request_id = None;
                st.pending_generation = None;
                break;
            };
            let (guard, timeout_res) = self
                .condvar
                .wait_timeout(st, remaining)
                .expect("roots barrier condvar poisoned");
            st = guard;
            if timeout_res.timed_out() {
                st.pending_request_id = None;
                st.pending_generation = None;
                break;
            }
        }
    }
}

/// Lightweight bounded concurrency semaphore to cap simultaneous worker threads / connections.
pub struct ConcurrencyLimiter {
    max: usize,
    in_flight: Mutex<usize>,
    condvar: Condvar,
}

pub struct ConcurrencyPermit {
    limiter: Arc<ConcurrencyLimiter>,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        let mut count = self
            .limiter
            .in_flight
            .lock()
            .expect("concurrency mutex poisoned");
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.limiter.condvar.notify_all();
        } else {
            self.limiter.condvar.notify_one();
        }
    }
}

impl ConcurrencyLimiter {
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max: max.max(1),
            in_flight: Mutex::new(0),
            condvar: Condvar::new(),
        })
    }

    pub fn acquire(self: &Arc<Self>) -> ConcurrencyPermit {
        let mut count = self.in_flight.lock().expect("concurrency mutex poisoned");
        while *count >= self.max {
            count = self
                .condvar
                .wait(count)
                .expect("concurrency condvar poisoned");
        }
        *count += 1;
        ConcurrencyPermit {
            limiter: Arc::clone(self),
        }
    }

    /// Wait up to `timeout` for all currently active permits to be released.
    /// Returns `true` if the server drained cleanly to zero in-flight operations.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let mut count = self.in_flight.lock().expect("concurrency mutex poisoned");
        let deadline = Instant::now() + timeout;
        while *count > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, res) = self
                .condvar
                .wait_timeout(count, remaining)
                .expect("concurrency condvar poisoned");
            count = guard;
            if res.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }
}

pub struct McpServer {
    sandbox: Arc<Sandbox>,
    metrics: Arc<MetricsRegistry>,
    active_requests: Arc<Mutex<HashMap<String, CancelToken>>>,
    limiter: Arc<ConcurrencyLimiter>,
}

impl McpServer {
    pub const DEFAULT_MAX_CONCURRENCY: usize = 64;

    pub fn new(sandbox: Arc<Sandbox>, metrics: Arc<MetricsRegistry>) -> Self {
        Self::with_max_concurrency(sandbox, metrics, Self::DEFAULT_MAX_CONCURRENCY)
    }

    pub fn with_max_concurrency(
        sandbox: Arc<Sandbox>,
        metrics: Arc<MetricsRegistry>,
        max_concurrency: usize,
    ) -> Self {
        Self {
            sandbox,
            metrics,
            active_requests: Arc::new(Mutex::new(HashMap::new())),
            limiter: ConcurrencyLimiter::new(max_concurrency),
        }
    }

    pub fn limiter(&self) -> &Arc<ConcurrencyLimiter> {
        &self.limiter
    }

    pub fn sandbox(&self) -> &Arc<Sandbox> {
        &self.sandbox
    }

    pub fn metrics(&self) -> &Arc<MetricsRegistry> {
        &self.metrics
    }

    /// Run the MCP server loop over a bidirectional transport (e.g. `stdio`) until EOF.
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

        let roots_barrier = Arc::new(RootsBarrier::new());
        let mut client_supports_roots = false;
        let mut workers = Vec::new();

        while let Some(raw_msg) = reader.read_message()? {
            let msg: JsonRpcMessage = match serde_json::from_str(&raw_msg) {
                Ok(m) => m,
                Err(err) => {
                    let resp =
                        JsonRpcResponse::err(Value::Null, -32700, format!("Parse error: {}", err));
                    send_response(&out_tx, resp);
                    continue;
                }
            };

            // Client response to a server-initiated request (e.g., `roots/list`)
            if msg.method.is_none() {
                roots_barrier.try_complete_response(&msg, &self.sandbox);
                continue;
            }

            let method = msg.method.as_deref().unwrap_or("");
            match method {
                "initialize" => {
                    client_supports_roots = msg
                        .params
                        .as_ref()
                        .and_then(|p| p.get("capabilities"))
                        .and_then(|c| c.get("roots"))
                        .map(|r| !r.is_null() && r != &Value::Bool(false))
                        .unwrap_or(false);

                    if let Some(id) = msg.id {
                        send_response(&out_tx, build_initialize_response(id, msg.params.as_ref()));
                    }
                }
                "notifications/initialized" => {
                    if client_supports_roots {
                        let req_id = roots_barrier.begin_refresh();
                        send_server_request(
                            &out_tx,
                            JsonRpcServerRequest::new(req_id, "roots/list", json!({})),
                        );
                    }
                }
                "notifications/cancelled" => {
                    if let Some(req_id) = msg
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
                    if let Some(roots_arr) = msg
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
                        let _ = self.sandbox.update_roots_from_uris(&uris, true);
                    } else {
                        let req_id = roots_barrier.begin_refresh();
                        send_server_request(
                            &out_tx,
                            JsonRpcServerRequest::new(req_id, "roots/list", json!({})),
                        );
                    }
                }
                "ping" => {
                    if let Some(id) = msg.id {
                        send_response(&out_tx, JsonRpcResponse::ok(id, json!({})));
                    }
                }
                "tools/list" => {
                    if let Some(id) = msg.id {
                        let tools = visible_tool_definitions(self.sandbox.is_global_read_only());
                        send_response(&out_tx, JsonRpcResponse::ok(id, json!({ "tools": tools })));
                    }
                }
                "resources/list" => {
                    if let Some(id) = msg.id {
                        send_response(&out_tx, JsonRpcResponse::ok(id, list_resources()));
                    }
                }
                "resources/templates/list" => {
                    if let Some(id) = msg.id {
                        send_response(&out_tx, JsonRpcResponse::ok(id, list_resource_templates()));
                    }
                }
                "resources/read" => {
                    let Some(id) = msg.id else {
                        continue;
                    };
                    let sandbox = Arc::clone(&self.sandbox);
                    let barrier = Arc::clone(&roots_barrier);
                    let limiter = Arc::clone(&self.limiter);
                    let tx = out_tx.clone();
                    let params = msg.params;
                    workers.retain(|h: &thread::JoinHandle<()>| !h.is_finished());
                    let permit = limiter.acquire();
                    let handle = thread::spawn(move || {
                        let _permit = permit;
                        barrier.wait_settled();
                        let resp = handle_read_resource(&sandbox, id, params.as_ref());
                        send_response(&tx, resp);
                    });
                    workers.push(handle);
                }
                "tools/call" => {
                    let Some(id) = msg.id else {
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
                    let barrier = Arc::clone(&roots_barrier);
                    let limiter = Arc::clone(&self.limiter);
                    let tx = out_tx.clone();
                    let params = msg.params.unwrap_or(Value::Null);

                    workers.retain(|h: &thread::JoinHandle<()>| !h.is_finished());
                    let permit = limiter.acquire();

                    let handle = thread::spawn(move || {
                        let _permit = permit;
                        barrier.wait_settled();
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
                    if let Some(id) = msg.id {
                        send_response(
                            &out_tx,
                            JsonRpcResponse::err(
                                id,
                                -32601,
                                format!("Method not found: {}", other),
                            ),
                        );
                    }
                }
            }
        }

        for handle in workers {
            let _ = handle.join();
        }
        drop(out_tx);
        let _ = writer_handle.join();
        Ok(())
    }

    /// Process a single stateless JSON-RPC message (used by Streamable HTTP transport).
    pub fn handle_stateless_value(&self, value: Value) -> Option<JsonRpcResponse> {
        let msg: JsonRpcMessage = match serde_json::from_value(value) {
            Ok(m) => m,
            Err(err) => {
                return Some(JsonRpcResponse::err(
                    Value::Null,
                    -32600,
                    format!("Invalid request: {}", err),
                ));
            }
        };

        let method = msg.method.as_deref()?;
        match method {
            "initialize" => msg
                .id
                .map(|id| build_initialize_response(id, msg.params.as_ref())),
            "notifications/initialized"
            | "notifications/cancelled"
            | "notifications/roots/list_changed" => None,
            "ping" => msg.id.map(|id| JsonRpcResponse::ok(id, json!({}))),
            "tools/list" => msg.id.map(|id| {
                let tools = visible_tool_definitions(self.sandbox.is_global_read_only());
                JsonRpcResponse::ok(id, json!({ "tools": tools }))
            }),
            "resources/list" => msg.id.map(|id| JsonRpcResponse::ok(id, list_resources())),
            "resources/templates/list" => msg
                .id
                .map(|id| JsonRpcResponse::ok(id, list_resource_templates())),
            "resources/read" => msg
                .id
                .map(|id| handle_read_resource(&self.sandbox, id, msg.params.as_ref())),
            "tools/call" => msg.id.map(|id| {
                let params = msg.params.unwrap_or(Value::Null);
                handle_tool_call(
                    &self.sandbox,
                    &self.metrics,
                    id,
                    params,
                    &CancelToken::new(),
                )
            }),
            other => msg
                .id
                .map(|id| JsonRpcResponse::err(id, -32601, format!("Method not found: {}", other))),
        }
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

fn build_initialize_response(id: Value, params: Option<&Value>) -> JsonRpcResponse {
    let requested_version = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    JsonRpcResponse::ok(
        id,
        json!({
            "protocolVersion": requested_version,
            "capabilities": {
                "tools": {
                    "listChanged": true
                },
                "resources": {
                    "listChanged": true
                }
            },
            "serverInfo": {
                "name": "mcp-filesystem-rs",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )
}

fn send_response(tx: &mpsc::Sender<String>, resp: JsonRpcResponse) {
    if let Ok(json) = serde_json::to_string(&resp) {
        let _ = tx.send(json);
    }
}

fn send_server_request(tx: &mpsc::Sender<String>, req: JsonRpcServerRequest) {
    if let Ok(json) = serde_json::to_string(&req) {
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

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file"
            | "read_text_file"
            | "read_media_file"
            | "read_multiple_files"
            | "write_file"
            | "append_file"
            | "edit_file"
            | "create_directory"
            | "list_directory"
            | "list_directory_with_sizes"
            | "directory_tree"
            | "move_file"
            | "copy_file"
            | "search_files"
            | "get_file_info"
            | "list_allowed_directories"
            | "grep_files"
            | "get_metrics"
    )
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

    // Unknown tools (or withheld write tools in global read-only mode) must reject with JSON-RPC -32602
    if !is_known_tool(name) {
        return JsonRpcResponse::err(id, -32602, format!("Tool {} not found", name));
    }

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
            let a: Args = parse_args(name, args)?;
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
            let a: Args = parse_args(name, args)?;
            let out = read_media_file(sandbox, &a.path, cancel)?;
            let resolved = sandbox.resolve(&a.path)?;
            let content = if out.mime_type.starts_with("image/") {
                ToolContent::Image {
                    data: out.data_base64,
                    mime_type: out.mime_type,
                }
            } else if out.mime_type.starts_with("audio/") {
                ToolContent::Audio {
                    data: out.data_base64,
                    mime_type: out.mime_type,
                }
            } else {
                ToolContent::Resource {
                    resource: EmbeddedBlobResource {
                        uri: crate::sandbox::path_to_file_url(&resolved.abs_path),
                        mime_type: out.mime_type,
                        blob: out.data_base64,
                    },
                }
            };
            let structured = serde_json::to_value(&content)
                .ok()
                .map(|c| json!({ "content": [c] }));
            Ok((
                CallToolResult {
                    content: vec![content],
                    structured_content: structured,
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
            let a: Args = parse_args(name, args)?;
            if a.paths.is_empty() {
                return Err(FsError::ValidationError(format!(
                    "Invalid arguments for tool {}: 'paths' must contain at least 1 entry",
                    name
                )));
            }
            let results = read_multiple_files(sandbox, &a.paths, cancel)?;
            let mut total_bytes = 0u64;
            let formatted: Vec<String> = results
                .into_iter()
                .map(|r| {
                    total_bytes += r.bytes_read;
                    match r.content {
                        Ok(body) => format!("{}:\n{}\n", r.path, body),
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
            let a: Args = parse_args(name, args)?;
            let out = write_file(sandbox, &a.path, &a.content, cancel)?;
            Ok((
                CallToolResult::text(format!("Successfully wrote to {}", a.path)),
                out.bytes_written,
            ))
        }
        "append_file" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
                content: String,
            }
            let a: Args = parse_args(name, args)?;
            let out = append_file(sandbox, &a.path, &a.content, cancel)?;
            Ok((
                CallToolResult::text(format!("Successfully appended to {}", a.path)),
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
            let a: Args = parse_args(name, args)?;
            let out = edit_file(sandbox, &a.path, &a.edits, a.dry_run, cancel)?;
            Ok((CallToolResult::text(out.diff), out.bytes_written))
        }
        "create_directory" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
            }
            let a: Args = parse_args(name, args)?;
            let _created = create_directory(sandbox, &a.path, cancel)?;
            Ok((
                CallToolResult::text(format!("Successfully created directory {}", a.path)),
                0,
            ))
        }
        "list_directory" => {
            #[derive(Deserialize)]
            struct Args {
                path: String,
            }
            let a: Args = parse_args(name, args)?;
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
            let a: Args = parse_args(name, args)?;
            if a.sort_by != "name" && a.sort_by != "size" {
                return Err(FsError::ValidationError(format!(
                    "Invalid arguments for tool {}: sortBy must be 'name' or 'size'",
                    name
                )));
            }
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
                #[serde(alias = "maxDepth")]
                depth: Option<usize>,
                #[serde(rename = "maxEntries", default = "default_max_entries")]
                max_entries: usize,
            }
            fn default_max_entries() -> usize {
                1000
            }
            let a: Args = parse_args(name, args)?;
            if a.depth == Some(0) {
                return Err(FsError::ValidationError(format!(
                    "Invalid arguments for tool {}: depth must be a positive integer (>= 1)",
                    name
                )));
            }
            let effective_depth = a.depth.unwrap_or(usize::MAX);
            let tree = directory_tree(
                sandbox,
                &a.path,
                &a.exclude_patterns,
                effective_depth,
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
            let a: Args = parse_args(name, args)?;
            let _ = move_file(sandbox, &a.source, &a.destination, cancel)?;
            Ok((
                CallToolResult::text(format!(
                    "Successfully moved {} to {}",
                    a.source, a.destination
                )),
                0,
            ))
        }
        "copy_file" => {
            #[derive(Deserialize)]
            struct Args {
                source: String,
                destination: String,
            }
            let a: Args = parse_args(name, args)?;
            let (_, _, copied) = copy_file(sandbox, &a.source, &a.destination, cancel)?;
            Ok((
                CallToolResult::text(format!(
                    "Successfully copied {} to {}",
                    a.source, a.destination
                )),
                copied,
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
            let a: Args = parse_args(name, args)?;
            let pattern_display = a.pattern.clone();
            let path_display = a.path.clone();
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
            let mut text = if out.matches.is_empty() {
                format!(
                    "No matches found for pattern '{}' in {}",
                    pattern_display, path_display
                )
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
            if !out.unreadable.is_empty() {
                text.push_str(&format!(
                    "\n\nWarning: some directories could not be read:\n{}",
                    out.unreadable.join("\n")
                ));
            }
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
            let a: Args = parse_args(name, args)?;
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
            let a: Args = parse_args(name, args)?;
            let info = get_file_info(sandbox, &a.path, cancel)?;
            let text = format_file_info(&info);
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
        unknown => Err(FsError::InvalidInput(format!("Tool {} not found", unknown))),
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(tool_name: &str, value: Value) -> Result<T, FsError> {
    serde_json::from_value(value).map_err(|e| {
        FsError::ValidationError(format!("Invalid arguments for tool {}: {}", tool_name, e))
    })
}

pub fn visible_tool_definitions(read_only: bool) -> Vec<ToolDefinition> {
    let all = tool_definitions();
    if read_only {
        all.into_iter()
            .filter(|t| t.annotations.read_only_hint)
            .collect()
    } else {
        all
    }
}

fn text_output_schema() -> Value {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "properties": {
            "content": { "type": "string" }
        },
        "required": ["content"]
    })
}

fn media_output_schema() -> Value {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "properties": {
            "content": {
                "type": "array",
                "items": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {
                                "type": { "const": "image" },
                                "data": { "type": "string" },
                                "mimeType": { "type": "string" }
                            },
                            "required": ["type", "data", "mimeType"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": { "const": "audio" },
                                "data": { "type": "string" },
                                "mimeType": { "type": "string" }
                            },
                            "required": ["type", "data", "mimeType"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": { "const": "resource" },
                                "resource": {
                                    "type": "object",
                                    "properties": {
                                        "uri": { "type": "string" },
                                        "mimeType": { "type": "string" },
                                        "blob": { "type": "string" }
                                    },
                                    "required": ["uri", "mimeType", "blob"]
                                }
                            },
                            "required": ["type", "resource"]
                        }
                    ]
                }
            }
        }
    })
}

pub fn tool_definitions() -> Vec<ToolDefinition> {
    let ro = ToolAnnotations {
        read_only_hint: true,
        idempotent_hint: true,
        destructive_hint: false,
        open_world_hint: false,
    };
    let rw_idempotent_destructive = ToolAnnotations {
        read_only_hint: false,
        idempotent_hint: true,
        destructive_hint: true,
        open_world_hint: false,
    };
    let rw_append = ToolAnnotations {
        read_only_hint: false,
        idempotent_hint: false,
        destructive_hint: false,
        open_world_hint: false,
    };
    let rw_non_idempotent_destructive = ToolAnnotations {
        read_only_hint: false,
        idempotent_hint: false,
        destructive_hint: true,
        open_world_hint: false,
    };
    let rw_idempotent_safe = ToolAnnotations {
        read_only_hint: false,
        idempotent_hint: true,
        destructive_hint: false,
        open_world_hint: false,
    };

    let out_text = text_output_schema();

    vec![
        ToolDefinition {
            name: "read_file",
            title: "Read File",
            description: "Read the complete contents of a file as text (deprecated alias for read_text_file).",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "tail": { "type": "integer", "minimum": 0 },
                    "head": { "type": "integer", "minimum": 0 }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "read_text_file",
            title: "Read Text File",
            description: "Read contents of a text file inside allowed directories. Supports optional 'head', 'tail' (backwards chunked), or 1-indexed line range ('offset_line'/'limit_lines').",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "tail": { "type": "integer", "minimum": 0, "description": "Read only the last N lines" },
                    "head": { "type": "integer", "minimum": 0, "description": "Read only the first N lines" },
                    "offset_line": { "type": "integer", "minimum": 1, "description": "1-indexed start line" },
                    "limit_lines": { "type": "integer", "minimum": 0, "description": "Max lines to read from offset_line" }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "read_media_file",
            title: "Read Media File",
            description: "Read an image, audio, or binary file and return base64 data with detected MIME type.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
            output_schema: media_output_schema(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "read_multiple_files",
            title: "Read Multiple Files",
            description: "Read the contents of multiple text files simultaneously. Failed reads report per-file errors without aborting the batch.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "paths": { "type": "array", "minItems": 1, "items": { "type": "string" } }
                },
                "required": ["paths"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "write_file",
            title: "Write File",
            description: "Atomically create or overwrite a file (temp file + rename, optional --fsync) inside an allowed writable directory.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
            output_schema: out_text.clone(),
            annotations: rw_idempotent_destructive,
        },
        ToolDefinition {
            name: "append_file",
            title: "Append File",
            description: "Append text verbatim to a file inside an allowed writable directory, creating the file if it does not exist. No newline is added automatically.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
            output_schema: out_text.clone(),
            annotations: rw_append,
        },
        ToolDefinition {
            name: "edit_file",
            title: "Edit File",
            description: "Make selective line-based edits to a text file with exact and whitespace-normalized matching, returning a git-style unified diff. Only line endings, and leading and trailing whitespace on whole lines, may differ. Whitespace inside a line must match.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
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
            output_schema: out_text.clone(),
            annotations: rw_non_idempotent_destructive.clone(),
        },
        ToolDefinition {
            name: "create_directory",
            title: "Create Directory",
            description: "Create a directory (and any missing parent directories) inside an allowed writable directory.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: rw_idempotent_safe.clone(),
        },
        ToolDefinition {
            name: "list_directory",
            title: "List Directory",
            description: "List files and subdirectories in a directory with [FILE]/[DIR] prefixes.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "list_directory_with_sizes",
            title: "List Directory with Sizes",
            description: "List directory contents with human-readable file sizes and summary totals, sorted by name or size.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sortBy": { "type": "string", "enum": ["name", "size"], "default": "name" }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "directory_tree",
            title: "Directory Tree",
            description: "Return a bounded recursive JSON tree of files and directories with optional glob exclusions and depth limit.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "excludePatterns": { "type": "array", "items": { "type": "string" }, "default": [] },
                    "depth": { "type": "integer", "exclusiveMinimum": 0, "description": "How many levels to descend (1 lists immediate entries; also accepted as maxDepth)" },
                    "maxDepth": { "type": "integer", "minimum": 1, "description": "Alias for depth" },
                    "maxEntries": { "type": "integer", "minimum": 1, "default": 1000 }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "move_file",
            title: "Move File",
            description: "Move or rename a file or directory within allowed writable directories.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "source": { "type": "string" },
                    "destination": { "type": "string" }
                },
                "required": ["source", "destination"]
            }),
            output_schema: out_text.clone(),
            annotations: rw_non_idempotent_destructive,
        },
        ToolDefinition {
            name: "copy_file",
            title: "Copy File",
            description: "Copy a file to a new destination inside allowed writable directories. Fails if the destination already exists.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "source": { "type": "string" },
                    "destination": { "type": "string" }
                },
                "required": ["source", "destination"]
            }),
            output_schema: out_text.clone(),
            annotations: rw_idempotent_safe,
        },
        ToolDefinition {
            name: "search_files",
            title: "Search Files",
            description: "Parallel, .gitignore-aware file search using compiled DFA glob matching inside allowed directories.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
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
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "get_file_info",
            title: "Get File Info",
            description: "Retrieve detailed file or directory metadata (size, timestamps, type, octal permissions).",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "list_allowed_directories",
            title: "List Allowed Directories",
            description: "List all root directories currently exposed by the capability sandbox.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {}
            }),
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "grep_files",
            title: "Grep Files",
            description: "Parallel ripgrep-style content search across files (regex or fixed string), automatically skipping binary files and honoring .gitignore.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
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
            output_schema: out_text.clone(),
            annotations: ro.clone(),
        },
        ToolDefinition {
            name: "get_metrics",
            title: "Get Metrics",
            description: "Return live per-tool latency telemetry (p50/p95/p99/avg ms, call counts, errors, bytes processed) and server uptime.",
            input_schema: json!({
                "$schema": JSON_SCHEMA_2020_12,
                "type": "object",
                "properties": {}
            }),
            output_schema: out_text,
            annotations: ro,
        },
    ]
}
