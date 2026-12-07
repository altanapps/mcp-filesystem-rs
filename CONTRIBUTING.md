# Contributing to `mcp-filesystem-rs`

Contributions, bug reports, security audits, and benchmark additions are welcome!

## Local Development

```bash
# Format check & strict Clippy (matches CI)
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings

# Run native integration & security tests
cargo test --all-targets

# Build optimized release binary
cargo build --release --bin mcp-filesystem-rs
```

## Running Benchmarks

### Rust-only stdio benchmark
```bash
cargo build --release
cargo run --release --example bench
```

### Head-to-head vs. `@modelcontextprotocol/server-filesystem`
```bash
node scripts/compare_bench.mjs \
  --rust-bin ./target/release/mcp-filesystem-rs \
  --node-entry /path/to/@modelcontextprotocol/server-filesystem/dist/index.js
```

## Security & Compatibility Guidelines
- **Preserve capability confinement:** All file opens and mutations must go through `cap_std::fs::Dir` handles in `src/sandbox.rs`.
- **Never block on special files:** Always check `symlink_metadata` before opening user-supplied paths so FIFOs/sockets cannot hang worker threads.
- **Avoid leaking outside filesystem errors:** Any path leaving allowed directories via symlinks must return `Access denied` without probing outside disk.
- **Keep `stdout` pure JSON-RPC:** All warnings, startup logs, and `--metrics-stderr` events must write strictly to `stderr`.
