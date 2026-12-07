# Security Policy

`mcp-filesystem-rs` is designed to expose local directories to AI agents inside a strict capability-based filesystem sandbox (`cap-std`). Security bugs—especially sandbox escapes, symlink traversal leaks, TOCTOU races, or cross-origin HTTP bypasses—are our highest priority.

## Supported Versions

| Version | Supported |
| :--- | :--- |
| `0.1.x` (latest release) | Yes |
| Older pre-releases | No |

## Reporting a Vulnerability

**Please do not open a public GitHub issue for security vulnerabilities.**

Instead, report vulnerabilities privately through GitHub Security Advisories:

- **Private Advisory Form:** https://github.com/altanapps/mcp-filesystem-rs/security/advisories/new

Please include:
1. Affected version (`mcp-filesystem-rs --version`) and OS/architecture.
2. Exact CLI flags used (e.g., `--transport`, `--read-only`, `--confine-roots`).
3. Minimal reproduction steps or proof-of-concept JSON-RPC request(s).
4. Expected vs. actual behavior (e.g., path accessed outside allowed roots, leaked `ENOENT`/`EACCES`, or unauthorized write).

We aim to acknowledge reports within 48 hours and coordinate a fix and release before public disclosure.

## Security Model & Scope

### In Scope (Core Invariants)
- **Sandbox boundary enforcement:** All file reads, writes, edits, copies, moves, directory listings, searches, and MCP `file://` resources must stay strictly inside the configured allowed directories (or active MCP Roots).
- **Zero outside-disk existence leakage:** Symlinks targeting paths outside allowed directories must fail with `Access denied` without probing or leaking `ENOENT`, `ENOTDIR`, `EACCES`, or `ELOOP` from outside the sandbox.
- **Root-alias re-verification:** Symlinked allowed root aliases (such as `/tmp` → `/private/tmp`) are re-verified on access so retargeting an alias outside the sandbox after startup is rejected.
- **Read-only enforcement:** `--read-only` and `--read-only-dir` must block all mutating operations.
- **Special-file safety:** FIFOs, sockets, and device nodes must not hang worker threads.
- **Streamable HTTP posture:** Loopback binding by default (`127.0.0.1:3001`), strict localhost `Origin` validation (HTTP `403` on non-localhost browser origins), bounded request body size, 30s socket timeouts, and bounded worker concurrency (`--max-concurrency`).

### Out of Scope
- Exposure of files *inside* explicitly configured allowed directories (that is intended behavior).
- Running `--transport streamable-http --host 0.0.0.0` directly on an untrusted public network without an authenticating reverse proxy / TLS terminator.
- Local OS privilege escalation by a user who already has shell access on the host.
