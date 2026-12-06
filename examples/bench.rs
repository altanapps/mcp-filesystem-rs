use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

fn main() {
    let bin_path = find_binary();
    println!("Benchmarking binary: {}", bin_path.display());

    let fixture = build_fixture(2_000);
    let root = fixture.path();
    println!(
        "Fixture ready at {} (2,000 nested source files + 500 gitignored files + 2 MiB log file)\n",
        root.display()
    );

    // 1. Cold-start benchmark (spawn + initialize + tools/list + exit)
    let cold_samples = bench_cold_start(&bin_path, root, 15);
    print_row("cold_start (spawn + init + tools/list)", &cold_samples);

    // 2. Warm persistent stdio session benchmarks
    let mut child = Command::new(&bin_path)
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn mcp-filesystem-rs");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut next_id = 1u64;

    // Handshake
    let _ = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "initialize",
        json!({ "protocolVersion": "2024-11-05" }),
    );

    let small_file = root.join("pkg_00/mod_00/file_000.rs");
    let big_log = root.join("large.log");
    let scratch_file = root.join("scratch_write.txt");

    let read_small = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        200,
        "read_text_file",
        || json!({ "path": small_file.to_string_lossy() }),
    );
    print_row("read_text_file (small ~1 KB)", &read_small);

    let tail_big = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        100,
        "read_text_file",
        || json!({ "path": big_log.to_string_lossy(), "tail": 25 }),
    );
    print_row("read_text_file (2 MiB log, tail=25)", &tail_big);

    let head_big = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        100,
        "read_text_file",
        || json!({ "path": big_log.to_string_lossy(), "head": 25 }),
    );
    print_row("read_text_file (2 MiB log, head=25)", &head_big);

    let write_samples = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        50,
        "write_file",
        || {
            json!({
                "path": scratch_file.to_string_lossy(),
                "content": "fn hello() {\n    println!(\"benchmark\");\n}\n"
            })
        },
    );
    print_row("write_file (atomic temp+sync+rename)", &write_samples);

    let edit_samples = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        50,
        "edit_file",
        || {
            json!({
                "path": scratch_file.to_string_lossy(),
                "edits": [{ "oldText": "println!(\"benchmark\");", "newText": "println!(\"benchmark\");" }],
                "dryRun": true
            })
        },
    );
    print_row("edit_file (diff dryRun)", &edit_samples);

    let list_samples = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        100,
        "list_directory",
        || json!({ "path": root.to_string_lossy() }),
    );
    print_row("list_directory (root)", &list_samples);

    let tree_samples = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        30,
        "directory_tree",
        || {
            json!({
                "path": root.to_string_lossy(),
                "excludePatterns": ["node_modules", ".git"],
                "maxDepth": 4,
                "maxEntries": 1000
            })
        },
    );
    print_row("directory_tree (1000 entries cap)", &tree_samples);

    let search_samples = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        30,
        "search_files",
        || {
            json!({
                "path": root.to_string_lossy(),
                "pattern": "**/*file_007.rs"
            })
        },
    );
    print_row("search_files (2,000 files, parallel)", &search_samples);

    let grep_samples = bench_tool(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        20,
        "grep_files",
        || {
            json!({
                "path": root.to_string_lossy(),
                "query": "NEEDLE_TOKEN_42",
                "maxMatches": 50
            })
        },
    );
    print_row("grep_files (2,000 files, parallel)", &grep_samples);

    // Fetch live server-side telemetry via get_metrics
    let metrics_resp = rpc_call(
        &mut stdin,
        &mut stdout,
        &mut next_id,
        "tools/call",
        json!({ "name": "get_metrics", "arguments": {} }),
    );
    let metrics_text = metrics_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("{}");
    println!("\nServer-reported get_metrics summary:\n{}", metrics_text);

    drop(stdin);
    let _ = child.wait();
}

fn bench_cold_start(bin: &Path, root: &Path, iters: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        let mut child = Command::new(bin)
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn binary");

        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut id = 1u64;
        let _ = rpc_call(
            &mut stdin,
            &mut stdout,
            &mut id,
            "initialize",
            json!({ "protocolVersion": "2024-11-05" }),
        );
        let _ = rpc_call(&mut stdin, &mut stdout, &mut id, "tools/list", json!({}));
        let elapsed = start.elapsed();

        drop(stdin);
        let _ = child.wait();
        samples.push(elapsed);
    }
    samples
}

fn bench_tool<F>(
    stdin: &mut impl Write,
    stdout: &mut impl BufRead,
    next_id: &mut u64,
    iters: usize,
    name: &str,
    mut args_fn: F,
) -> Vec<Duration>
where
    F: FnMut() -> Value,
{
    // Warmup
    let _ = rpc_call(
        stdin,
        stdout,
        next_id,
        "tools/call",
        json!({ "name": name, "arguments": args_fn() }),
    );

    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let params = json!({ "name": name, "arguments": args_fn() });
        let start = Instant::now();
        let resp = rpc_call(stdin, stdout, next_id, "tools/call", params);
        let elapsed = start.elapsed();
        assert!(
            resp["result"]["isError"].is_null(),
            "tool '{}' errored during benchmark: {}",
            name,
            resp
        );
        samples.push(elapsed);
    }
    samples
}

fn rpc_call(
    stdin: &mut impl Write,
    stdout: &mut impl BufRead,
    next_id: &mut u64,
    method: &str,
    params: Value,
) -> Value {
    let id = *next_id;
    *next_id += 1;
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    writeln!(stdin, "{}", payload).expect("write rpc");
    stdin.flush().expect("flush rpc");

    let mut line = String::new();
    stdout.read_line(&mut line).expect("read rpc response");
    serde_json::from_str(&line).expect("parse rpc response")
}

fn build_fixture(num_files: usize) -> TempDir {
    let tmp = TempDir::new().expect("create tempdir");
    let root = tmp.path();

    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();

    // 2,000 nested source files (20 packages x 10 modules x 10 files)
    let mut created = 0usize;
    'outer: for pkg in 0..20 {
        for module in 0..10 {
            let dir = root.join(format!("pkg_{:02}/mod_{:02}", pkg, module));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..10 {
                if created >= num_files {
                    break 'outer;
                }
                let marker = if created.is_multiple_of(100) {
                    "NEEDLE_TOKEN_42"
                } else {
                    "regular_symbol"
                };
                let body = format!(
                    "// Module {pkg}/{module} file {f}\npub fn handler_{created}(x: u64) -> u64 {{\n    let tag = \"{marker}\";\n    let _ = tag.len();\n    x.wrapping_mul(31).wrapping_add({created})\n}}\n"
                )
                .repeat(6);
                fs::write(dir.join(format!("file_{:03}.rs", f)), body).unwrap();
                created += 1;
            }
        }
    }

    // 500 gitignored files under node_modules/
    let nm = root.join("node_modules/fake_dep");
    fs::create_dir_all(&nm).unwrap();
    for i in 0..500 {
        fs::write(
            nm.join(format!("mod_{:03}.js", i)),
            "export const x = 'NEEDLE_TOKEN_42';\n",
        )
        .unwrap();
    }

    // 2 MiB log file for head/tail benchmarks
    let mut log_buf = String::with_capacity(2 * 1024 * 1024);
    for i in 0..32_000 {
        log_buf.push_str(&format!(
            "2026-12-06T21:00:00Z INFO request_id={:06} latency_ms=0.42 status=200\n",
            i
        ));
    }
    fs::write(root.join("large.log"), log_buf).unwrap();

    tmp
}

fn find_binary() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let release = manifest_dir.join("target/release/mcp-filesystem-rs");
    if release.exists() {
        return release;
    }
    let debug = manifest_dir.join("target/debug/mcp-filesystem-rs");
    if debug.exists() {
        return debug;
    }
    panic!("Build the binary first with `cargo build --release`");
}

fn print_row(label: &str, samples: &[Duration]) {
    let mut us: Vec<u64> = samples.iter().map(|d| d.as_micros() as u64).collect();
    us.sort_unstable();
    let p50 = percentile(&us, 0.50) as f64 / 1000.0;
    let p95 = percentile(&us, 0.95) as f64 / 1000.0;
    let p99 = percentile(&us, 0.99) as f64 / 1000.0;
    let avg = (us.iter().sum::<u64>() as f64 / us.len() as f64) / 1000.0;
    let ops = if avg > 0.0 { 1000.0 / avg } else { 0.0 };
    println!(
        "{:<42} p50={:>7.3}ms  p95={:>7.3}ms  p99={:>7.3}ms  avg={:>7.3}ms  ({:>7.0} ops/s)",
        label, p50, p95, p99, avg, ops
    );
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    let idx = ((sorted.len() as f64 * pct).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}
