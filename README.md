# mcp-filesystem-rs

A high-performance, capability-sandboxed **Rust** re-architecture of the official [Model Context Protocol Filesystem Server](https://github.com/modelcontextprotocol/servers/tree/main/src/filesystem) (`@modelcontextprotocol/server-filesystem`), shipped as a single static binary with parallel `ripgrep`-style search, `grep_files` content search, and built-in latency telemetry.

## Why Rebuild It in Rust?

| Layer | Reference (`@modelcontextprotocol/server-filesystem`) | `mcp-filesystem-rs` |
| :--- | :--- | :--- |
| **Runtime** | Node.js / TypeScript (`npx`, ~250–400 ms cold start) | Native Rust single binary (<10 ms cold start) |
| **Sandboxing** | String path prefix checks + `fs.realpath` per op | Kernel capability directory handles (`cap-std` / `openat2`) |
| **Search & Tree** | Single-threaded `readdir` + `minimatch` | Parallel `.gitignore`-aware walker (`ignore`) + compiled DFA globs (`globset`) |
| **Content Search** | Not included | Built-in parallel `grep_files` with regex, context lines & binary skipping |
| **Writes & Edits** | Direct writes + main-thread JS diff | Atomic temp-file + `sync_data` + `rename` + native `similar` unified diff |
| **Concurrency** | Single JS thread + 4-thread libuv pool | Concurrent request workers + lock-free `notifications/cancelled` aborts |
| **Observability** | None | Live `get_metrics` tool (`p50`/`p95`/`p99`) + optional JSON `stderr` telemetry |

## Tools Provided

Full drop-in parity with `@modelcontextprotocol/server-filesystem` plus content search and observability:

- **Reading:** `read_text_file` (`head`, backwards-chunked `tail`, `offset_line`/`limit_lines`), `read_file` (alias), `read_media_file` (base64 + MIME), `read_multiple_files`
- **Writing & Editing:** `write_file` (atomic), `edit_file` (exact + indentation-preserving whitespace match + unified diff + `dryRun`), `create_directory`, `move_file`
- **Directory & Metadata:** `list_directory`, `list_directory_with_sizes`, `directory_tree` (bounded depth/entries + glob excludes), `get_file_info`, `list_allowed_directories`
- **Search & Telemetry:** `search_files` (parallel DFA glob walker), `grep_files` (parallel regex/literal content search), `get_metrics` (live latency percentiles)

## Quickstart

### Build
```bash
cargo build --release
```

### Run (stdio)
```bash
./target/release/mcp-filesystem-rs /path/to/allowed/dir1 /path/to/allowed/dir2
```

### CLI Flags
```text
--read-only               Disable all mutating tools globally
--read-only-dir <DIR>     Expose additional directories as strictly read-only
--max-read-bytes <BYTES>  Max size per full file read (default: 10 MiB)
--metrics-stderr          Emit per-tool JSON latency logs to stderr
```

### MCP Client Configuration
```json
{
  "mcpServers": {
    "filesystem": {
      "command": "/path/to/mcp-filesystem-rs",
      "args": ["/path/to/allowed/dir"]
    }
  }
}
```

## Testing & Benchmarks

```bash
# Run full integration & security test suite
cargo test

# Build release binary and run end-to-end stdio latency benchmark suite
cargo build --release
cargo run --release --example bench
```

## Architecture

```text
src/
├── main.rs        # CLI flags (clap), root initialization, stdio boot
├── sandbox.rs     # Capability-based Sandbox (cap_std::fs::Dir + MCP Roots)
├── cancel.rs      # Lock-free CancelToken wired to notifications/cancelled
├── metrics.rs     # Per-tool latency histograms (p50/p95/p99) & stderr JSON logging
├── protocol.rs    # JSON-RPC 2.0 & MCP schema types
├── transport.rs   # Transport trait + StdioTransport + ChannelTransport
├── server.rs      # Concurrent McpServer router & tool schema registry
└── ops/
    ├── read.rs    # Bounded full read, streaming head, backwards-chunked tail, media, batch
    ├── write.rs   # Atomic write, pattern/whitespace edit + unified diff, mkdir, move
    ├── dir.rs     # Directory listing, sizes, bounded JSON tree, file metadata
    ├── search.rs  # Parallel ignore::WalkParallel + globset DFA search
    └── grep.rs    # Parallel capability-opened regex/fixed-string content search
```
