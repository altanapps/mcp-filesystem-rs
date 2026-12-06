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

- **Resources:** `file://{+path}` resource template (`resources/templates/list`, `resources/list`, `resources/read` with UTF-8/MIME sniffing and `-32002` `ResourceNotFoundError`)
- **Reading:** `read_text_file` (`head`, backwards-chunked `tail`, `offset_line`/`limit_lines`), `read_file` (alias), `read_media_file` (base64 + MIME + `structuredContent`), `read_multiple_files`
- **Writing & Editing:** `write_file` (in-place on existing files to preserve inode/permissions/hard links per `#4512`, atomic `create_new` for new files), `append_file`, `edit_file` (exact + tab/space-aware reindenting + fenced unified diff + `dryRun`), `create_directory`, `move_file`, `copy_file` (preserves permissions & mtime)
- **Directory & Metadata:** `list_directory`, `list_directory_with_sizes` (unknown-size symlink handling), `directory_tree` (bounded `depth`/`maxDepth` & `maxEntries` + glob excludes), `get_file_info` (includes `hardLinks`), `list_allowed_directories`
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

### Run (Streamable HTTP)
```bash
./target/release/mcp-filesystem-rs --transport streamable-http --port 3001 /path/to/allowed/dir
# Endpoint: http://127.0.0.1:3001/mcp
```

### Run (Docker)
```bash
docker build -t mcp-filesystem-rs .
docker run -i --rm \
  --mount type=bind,src=/path/to/allowed/dir,dst=/workspace \
  mcp-filesystem-rs /workspace
```

### CLI Flags
```text
--transport <MODE>        stdio (default) or streamable-http
--host <HOST>             HTTP bind host (default: HOST env var or 127.0.0.1)
--port <PORT>             HTTP bind port (default: PORT env var or 3001)
--read-only               Disable all mutating tools globally (and omit them from tools/list)
--read-only-dir <DIR>     Expose additional directories as strictly read-only
--confine-roots           Confine dynamic client MCP Roots within CLI allowed directories
--max-read-bytes <BYTES>  Max size per full file read (default: 10 MiB)
--fsync                   Call fsync (sync_data) before atomic rename on every write/edit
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

## Benchmarks vs. `@modelcontextprotocol/server-filesystem`

End-to-end `stdio` and Streamable HTTP benchmarks comparing `mcp-filesystem-rs` (`2.6 MB` stripped release binary, `rustc 1.96.0`) against `@modelcontextprotocol/server-filesystem` **v2.4.2** (invoked directly via `node dist/index.js` on Node `v26.13.1`, excluding `npx` resolution overhead) on macOS Apple Silicon using a **10,000-file monorepo fixture** (+ 2,500 gitignored `node_modules` files + 2 MiB log + 2 MiB PNG + 5,000-line Rust file):

### Startup, Scale, Concurrency & HTTP
| Benchmark | Node v2.4.2 (p50) | Rust (p50) | Speedup | Node (p95) | Rust (p95) |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `search_files` (12.5k default w/ `node_modules`) | 1,211.97 ms | **5.85 ms** | **207.0× faster** | 1,219.21 ms | **5.95 ms** |
| `search_files` (10k files, excl `node_modules`) | 1,021.51 ms | **5.88 ms** | **173.7× faster** | 1,041.25 ms | **5.97 ms** |
| `cold_start` (`initialize` + `tools/list`) | 91.17 ms | **2.52 ms** | **36.2× faster** | 92.62 ms | **2.87 ms** |
| `HTTP POST /mcp` 16× concurrent burst (wall) | 6.88 ms | **1.43 ms** | **4.8× faster** | 9.79 ms | **1.48 ms** |
| `HTTP POST /mcp` sequential read | 0.86 ms | **0.24 ms** | **3.6× faster** | 1.36 ms | **0.29 ms** |
| HOL: `read_text_file` **during** 10k `search_files` | 0.99 ms | **0.30 ms** | **3.3× faster** | 1.15 ms | **0.35 ms** |
| `stdio` 32× concurrent reads (wall) | 2.55 ms | **0.87 ms** | **2.9× faster** | 2.91 ms | **0.93 ms** |
| Workflow: find symbol in 1,000 files (`grep_files` vs search+batch read) | 41.05 ms | **27.27 ms** | **1.5× faster** | 41.57 ms | **28.91 ms** |
| **Peak RSS (under heavy load)** | **114.19 MB** | **30.97 MB** | **3.7× lower** | — | — |
| **Peak RSS (idle / single read)** | **79.70 MB** | **6.78 MB** | **11.8× lower** | — | — |

### Single-Call Tool Operations (`stdio`)
| Benchmark | Node v2.4.2 (p50) | Rust (p50) | Speedup | Node (p95) | Rust (p95) |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `list_directory_with_sizes` (root, 50+ entries) | 2.50 ms | **0.12 ms** | **21.0× faster** | 2.72 ms | **0.15 ms** |
| `directory_tree` (200 files, `depth=3`) | 3.13 ms | **0.64 ms** | **4.9× faster** | 3.42 ms | **0.71 ms** |
| `copy_file` + `move_file` (pair) | 0.91 ms | **0.22 ms** | **4.1× faster** | 1.12 ms | **0.44 ms** |
| `read_text_file` (2 MiB, `head=25`) | 0.22 ms | **0.06 ms** | **3.7× faster** | 0.25 ms | **0.08 ms** |
| `read_text_file` (100 rotating ~1 KB files) | 0.26 ms | **0.08 ms** | **3.4× faster** | 0.37 ms | **0.10 ms** |
| `append_file` (log line) | 0.21 ms | **0.06 ms** | **3.4× faster** | 0.25 ms | **0.09 ms** |
| `read_text_file` (2 MiB, `tail=25`) | 0.20 ms | **0.06 ms** | **3.3× faster** | 0.25 ms | **0.07 ms** |
| `read_multiple_files` (20 files) | 1.74 ms | **0.54 ms** | **3.2× faster** | 1.94 ms | **0.63 ms** |
| `get_file_info` (`stat`) | 0.13 ms | **0.04 ms** | **2.8× faster** | 0.15 ms | **0.05 ms** |
| `read_text_file` (2 MiB, full) | 5.41 ms | **2.76 ms** | **2.0× faster** | 6.42 ms | **3.31 ms** |
| `write_file` (atomic temp + `rename`) | 0.29 ms | **0.17 ms** | **1.7× faster** | 0.48 ms | **0.30 ms** |
| `read_media_file` (2 MiB PNG → base64) | 4.62 ms | **3.57 ms** | **1.3× faster** | 6.43 ms | **3.94 ms** |
| `edit_file` (5,000 lines, real write `dryRun: false`) | 1.07 ms | **1.05 ms** | **1.0× (tied)** | 1.43 ms | **1.17 ms** |

> **Notes on realism:**
> - On large payload serialization (`read_media_file` 2 MiB base64) and single-file 5,000-line `edit_file`, Node's C++ `Buffer` and V8 JIT narrow the gap to ~1.0–1.3×.
> - On directory traversal (`search_files`, `list_directory_with_sizes`), cold starts, concurrency, HTTP bursts, and memory footprint, the Rust capability-sandboxed architecture wins by **3× to 207×**.
> - Enabling `--fsync` adds an explicit `sync_data()` flush before atomic `rename` (~3.8 ms on APFS SSDs) for strict crash durability.

## Testing & Benchmarks

```bash
# Run full integration & security test suite
cargo test

# Build release binary and run Rust-only stdio benchmark suite
cargo build --release
cargo run --release --example bench

# Run head-to-head comparison against @modelcontextprotocol/server-filesystem
node scripts/compare_bench.mjs \
  --rust-bin ./target/release/mcp-filesystem-rs \
  --node-entry /path/to/@modelcontextprotocol/server-filesystem/dist/index.js
```

## Architecture

```text
src/
├── main.rs        # CLI flags (clap), root initialization, stdio / HTTP boot
├── http.rs        # Stateless Streamable HTTP transport (/mcp, localhost Origin check)
├── resources.rs   # MCP file://{+path} resource template & resources/read handler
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
