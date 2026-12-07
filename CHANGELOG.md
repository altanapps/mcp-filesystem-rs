# Changelog

All notable changes to `mcp-filesystem-rs` are documented in this file.

## [0.1.0] - 2026-12-07

### Highlights
- Initial release of `mcp-filesystem-rs`: a 2.6 MB single-binary Rust replacement for `@modelcontextprotocol/server-filesystem` (v2.4.2 parity + `grep_files` + latency telemetry).
- **Capability-based sandboxing (`cap-std`):** Every file and directory operation executes through pre-opened `cap_std::fs::Dir` handles with top-down POSIX symlink confinement, retargeted root-alias verification (`#5183`), FIFO non-blocking protection, and `U+FFFD` unrepresentable UTF-8 path guards.
- **Full MCP tool & resource parity:** All 16 official tools (`read_file`, `read_text_file`, `read_media_file`, `read_multiple_files`, `write_file`, `append_file`, `edit_file`, `create_directory`, `list_directory`, `list_directory_with_sizes`, `directory_tree`, `move_file`, `copy_file`, `search_files`, `get_file_info`, `list_allowed_directories`) plus `file://{+path}` MCP File Resources, `structuredContent`, `outputSchema` (JSON Schema 2020-12), all 4 boolean `ToolAnnotations`, and server-initiated `roots/list` with `--confine-roots`.
- **Rust-native extras:** Parallel `ripgrep`-style `grep_files` content search, live `get_metrics` (`p50`/`p95`/`p99`) + `--metrics-stderr` JSON telemetry, `offset_line`/`limit_lines` range reads, and opt-in `--fsync` durability.
- **Dual transport:** Zero-dependency `stdio` and stateless Streamable HTTP (`--transport streamable-http` on `/mcp` with localhost `Origin` validation).
- **Verified compatibility:** Passes 271/271 (100%) real out-of-process tests across the 11 core upstream `modelcontextprotocol/servers` protocol suites (355/357 across 22 suites).
- **Packaging:** Multi-stage distroless `Dockerfile`, `install.sh` one-liner, and GitHub Actions CI + multi-platform Release workflows.
