<div align="center">

# `mcp-filesystem-rs`

**A 2.6 MB, capability-sandboxed Rust drop-in replacement for the official [Model Context Protocol Filesystem Server](https://github.com/modelcontextprotocol/servers/tree/main/src/filesystem).**

Up to **207× faster** file search · **36× faster** cold start · **11.8× lower** idle RAM · Built-in `ripgrep`-style `grep_files` & live latency telemetry.

[![CI](https://github.com/altanapps/mcp-filesystem-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/altanapps/mcp-filesystem-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/altanapps/mcp-filesystem-rs?color=f97316)](https://github.com/altanapps/mcp-filesystem-rs/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Binary Size](https://img.shields.io/badge/binary-2.6%20MB-22c55e)](#benchmarks-vs-modelcontextprotocolserver-filesystem)
[![MCP Conformance](https://img.shields.io/badge/upstream%20MCP%20tests-271%2F271%20core-22c55e)](#upstream-mcp-conformance)

<br />

<img src="assets/benchmarks.svg" alt="Benchmark comparison: mcp-filesystem-rs vs @modelcontextprotocol/server-filesystem v2.4.2" width="100%" />

</div>

---

## Why `mcp-filesystem-rs`?

The official Node.js `@modelcontextprotocol/server-filesystem` is a great reference implementation, but in large repositories, containerized agent sandboxes, or multi-agent harnesses it hits real runtime ceilings: >1 s recursive file searches on 10k-file trees, ~80–114 MB RAM per spawned process, ~90–400 ms cold starts, and no content search tool.

`mcp-filesystem-rs` re-architects the entire server in native Rust with zero runtime dependencies:

- **Single 2.6 MB static binary (~15 MB distroless Docker image):** Starts in **2.5 ms**, uses **6.8 MB** idle RSS (vs. 79.7 MB for Node), and requires no Node.js runtime or `node_modules`.
- **Up to 207× faster at monorepo scale:** Powered by `ripgrep`'s parallel `.gitignore`-aware walker (`ignore`) and compiled DFA globs (`globset`), scanning 10,000 files in **~5.8 ms** instead of **>1,000 ms**.
- **Built-in parallel `grep_files`:** Eliminates multi-turn `search_files` + `read_multiple_files` loops, saving LLM round-trips and prompt tokens.
- **Battle-tested MCP compatibility:** Verified directly against the official `modelcontextprotocol/servers` Vitest suite — **271 / 271 (100%)** real core wire-protocol tests pass (including `file://{+path}` MCP Resources, `structuredContent`, `outputSchema`, `roots/list`, and Streamable HTTP).
- **Kernel capability sandboxing (`cap-std`):** Opens every allowed root as a capability directory handle (`openat2` on Linux, component-wise `O_NOFOLLOW` on macOS/BSD) with top-down symlink confinement and non-blocking FIFO guards.
- **Built-in observability:** Live `get_metrics` tool (`p50`/`p95`/`p99`, call counts, bytes processed) plus optional `--metrics-stderr` structured JSON logs.

---

## Quick Install

### macOS & Linux (One-Line Installer with SHA-256 Verification)
```sh
curl -fsSL https://raw.githubusercontent.com/altanapps/mcp-filesystem-rs/main/install.sh | sh
```

### Pre-Built Binaries
Download macOS (`arm64`/`x64`), Linux (`x64`/`arm64`), or Windows (`x64`) binaries from [GitHub Releases](https://github.com/altanapps/mcp-filesystem-rs/releases).

### From Source (Cargo)
```bash
cargo install --git https://github.com/altanapps/mcp-filesystem-rs
```

### Docker (~15 MB non-root distroless image)
```bash
docker build -t mcp-filesystem-rs .
docker run -i --rm \
  --mount type=bind,src=/path/to/allowed/dir,dst=/workspace \
  mcp-filesystem-rs /workspace
```

---

## Client Configuration

<details open>
<summary><strong>Claude Desktop / Cursor / Windsurf (<code>stdio</code>)</strong></summary>

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "mcp-filesystem-rs",
      "args": ["/path/to/allowed/dir1", "/path/to/allowed/dir2"]
    }
  }
}
```

</details>

<details>
<summary><strong>VS Code (<code>.vscode/mcp.json</code>)</strong></summary>

```json
{
  "servers": {
    "filesystem": {
      "type": "stdio",
      "command": "mcp-filesystem-rs",
      "args": ["${workspaceFolder}"]
    }
  }
}
```

</details>

<details>
<summary><strong>Streamable HTTP (<code>--transport streamable-http</code>)</strong></summary>

```bash
mcp-filesystem-rs --transport streamable-http --host 127.0.0.1 --port 3001 /path/to/allowed/dir
# Endpoint: http://127.0.0.1:3001/mcp (enforces localhost Origin validation)
```

</details>

---

## Architecture

<img src="assets/architecture.svg" alt="mcp-filesystem-rs architecture diagram" width="100%" />

### Security Model
- **Capability Directory Handles (`cap-std`):** Allowed directories are opened once as kernel `Dir` descriptors; all file opens, reads, writes, edits, copies, and moves execute exclusively through those handles.
- **Zero Outside-Disk Leakage:** Paths are walked top-down from the allowed root. Any symlink whose target leaves allowed directories is rejected immediately with `Access denied`—never probing or leaking `ENOENT`/`ENOTDIR`/`EACCES`/`ELOOP` from outside the sandbox.
- **Dynamic Alias Verification (`#5183`):** Symlinked root aliases (such as `/tmp` → `/private/tmp` on macOS) are re-checked on access so retargeting a root alias outside the sandbox after startup is blocked.
- **Special-File & Encoding Guards:** Checks `symlink_metadata` before `open()` so POSIX FIFOs/sockets can never hang worker threads; rejects `NUL` bytes, `U+FFFD` unrepresentable UTF-8 paths, and Windows drive paths on POSIX hosts.
- **Inode & Permission Preservation (`#4512`):** Overwriting or editing an existing file writes in place—preserving inode, birthtime, permissions, hard links, and honoring `0444` read-only files—while newly created files use atomic temp-file + `rename` (with optional `--fsync`).

See [SECURITY.md](SECURITY.md) for the full threat model and vulnerability disclosure policy.

---

## Tools & Resources

Full drop-in parity with `@modelcontextprotocol/server-filesystem` **v2.4.2** (16 tools + `file://{+path}` MCP resources), plus 2 Rust-native additions:

| Category | Tools / Endpoints |
| :--- | :--- |
| **MCP Resources** | `file://{+path}` (`resources/templates/list`, `resources/list`, `resources/read` with UTF-8/MIME sniffing) |
| **Reading** | `read_text_file` (`head`, backwards-chunked `tail`, `offset_line`/`limit_lines`), `read_file` (alias), `read_media_file`, `read_multiple_files` |
| **Writing & Editing** | `write_file`, `append_file`, `edit_file` (exact + tab/space-aware reindenting + fenced unified diff + `dryRun`), `create_directory`, `move_file`, `copy_file` |
| **Directory & Info** | `list_directory`, `list_directory_with_sizes`, `directory_tree` (bounded `depth`/`maxEntries`), `get_file_info` (includes `hardLinks`), `list_allowed_directories` |
| **Search & Telemetry** | `search_files` (parallel `.gitignore`-aware DFA glob walker), **`grep_files`** *(extra — parallel regex/literal content search)*, **`get_metrics`** *(extra — live `p50`/`p95`/`p99` telemetry)* |

### CLI Flags
```text
--transport <MODE>        stdio (default) or streamable-http
--host <HOST>             HTTP bind host (default: HOST env var or 127.0.0.1)
--port <PORT>             HTTP bind port (default: PORT env var or 3001)
--read-only               Disable all mutating tools globally (and omit them from tools/list)
--read-only-dir <DIR>     Expose additional directories as strictly read-only
--confine-roots           Confine dynamic client MCP Roots within CLI allowed directories
--max-read-bytes <BYTES>  Max size per full file read (default: 10 MiB)
--max-concurrency <N>     Max concurrent tool/HTTP worker threads (default: 64)
--fsync                   Call fsync (sync_data) before returning on writes/edits
--metrics-stderr          Emit per-tool JSON latency logs to stderr
```

---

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

<details>
<summary><strong>Full Single-Call Tool Benchmark Table (13 operations)</strong></summary>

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
| `write_file` (small overwrite) | 0.29 ms | **0.17 ms** | **1.7× faster** | 0.48 ms | **0.30 ms** |
| `read_media_file` (2 MiB PNG → base64) | 4.62 ms | **3.57 ms** | **1.3× faster** | 6.43 ms | **3.94 ms** |
| `edit_file` (5,000 lines, real write `dryRun: false`) | 1.07 ms | **1.05 ms** | **1.0× (tied)** | 1.43 ms | **1.17 ms** |

</details>

> **Honest notes on where it matters (and where it doesn't):**
> - **Biggest wins:** 10k+ file searches (**174×–207×**), container/sandbox footprints (**2.6 MB** binary, **11.8×** less idle RAM), cold starts (**36×**), concurrent HTTP/stdio bursts (**3×–5×**), and `grep_files` eliminating multi-turn LLM file-reading loops.
> - **Where the gap narrows:** Single large-payload base64 encodes (`read_media_file`, 1.3×) and 5,000-line single-file edits (~1.0×) are bounded by C++/OS I/O and IPC serialization. Enabling `--fsync` adds ~3.8 ms of SSD flush latency on APFS for strict power-loss durability.

---

## Upstream MCP Conformance

Rather than relying only on self-written tests, `mcp-filesystem-rs` was plugged directly into the official [`modelcontextprotocol/servers`](https://github.com/modelcontextprotocol/servers) Vitest harness (`StdioClientTransport` + `@modelcontextprotocol/client`) across **22 protocol test suites (450 tests)**:

| Suite Scope | Real Out-of-Process Tests Passed | Notes |
| :--- | :---: | :--- |
| **Core 11 protocol suites** (`server-tools`, `server-paths`, `file-resources`, `outside-path-errors`, `append-file`, `copy-file`, `directory-tree-depth`, `edit-trailing-newline`, `tool-annotations`, `read-anchored`, `list-anchored`) | **271 / 271 (100%)** | Excludes 49 in-process Node `vi.spyOn(fs)` mocks & 5 name/tool-count identity pins (`18` vs `16` tools) |
| **Expanded 22 protocol suites** (adding `server-roots`, `move-into-own-subtree`, `missing-parent-error`, `exclude-glob-prunes-dir`, `search-exclude-patterns`, `search-unreadable`, `unrepresentable-request-paths`, `edit-file-mismatch`, etc.) | **355 / 357 (99.4%)** | Remaining 2 are prose wording checks in `edit-file-mismatch.test.ts` |

### Reproduce Locally
```bash
# Run native Rust integration & security tests
cargo test --all-targets

# Run Rust-only stdio benchmarks
cargo build --release
cargo run --release --example bench

# Run head-to-head comparison against @modelcontextprotocol/server-filesystem
node scripts/compare_bench.mjs \
  --rust-bin ./target/release/mcp-filesystem-rs \
  --node-entry /path/to/@modelcontextprotocol/server-filesystem/dist/index.js
```

---

## Contributing & License

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md). Licensed under the [MIT License](LICENSE).
