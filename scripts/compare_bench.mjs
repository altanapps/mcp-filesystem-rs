#!/usr/bin/env node
/**
 * Side-by-side stdio JSON-RPC benchmark:
 *   @modelcontextprotocol/server-filesystem (Node.js) vs mcp-filesystem-rs (Rust)
 *
 * Usage:
 *   node scripts/compare_bench.mjs \
 *     --rust-bin ./target/release/mcp-filesystem-rs \
 *     --node-entry /path/to/@modelcontextprotocol/server-filesystem/dist/index.js \
 *     [--json-out /tmp/results.json]
 */

import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { performance } from "node:perf_hooks";

function parseArgs(argv) {
  const args = {};
  for (let i = 2; i < argv.length; i++) {
    const key = argv[i];
    if (key.startsWith("--") && i + 1 < argv.length) {
      args[key.slice(2)] = argv[++i];
    }
  }
  return args;
}

function createFixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mcp-fs-compare-"));
  fs.mkdirSync(path.join(root, ".git"), { recursive: true });
  fs.writeFileSync(path.join(root, ".gitignore"), "node_modules/\n");

  let created = 0;
  for (let pkg = 0; pkg < 20; pkg++) {
    for (let mod = 0; mod < 10; mod++) {
      const dir = path.join(
        root,
        `pkg_${String(pkg).padStart(2, "0")}`,
        `mod_${String(mod).padStart(2, "0")}`
      );
      fs.mkdirSync(dir, { recursive: true });
      for (let f = 0; f < 10; f++) {
        const marker = created % 100 === 0 ? "NEEDLE_TOKEN_42" : "regular_symbol";
        const chunk = `// Module ${pkg}/${mod} file ${f}\npub fn handler_${created}(x: u64) -> u64 {\n    let tag = "${marker}";\n    let _ = tag.len();\n    x.wrapping_mul(31).wrapping_add(${created})\n}\n`;
        fs.writeFileSync(
          path.join(dir, `file_${String(f).padStart(3, "0")}.rs`),
          chunk.repeat(6)
        );
        created++;
      }
    }
  }

  // 500 gitignored files under node_modules
  const nm = path.join(root, "node_modules", "fake_dep");
  fs.mkdirSync(nm, { recursive: true });
  for (let i = 0; i < 500; i++) {
    fs.writeFileSync(
      path.join(nm, `mod_${String(i).padStart(3, "0")}.js`),
      "export const x = 'NEEDLE_TOKEN_42';\n"
    );
  }

  // 2 MiB log file (~32,000 lines)
  const logLines = [];
  for (let i = 0; i < 32_000; i++) {
    logLines.push(
      `2026-12-06T21:00:00Z INFO request_id=${String(i).padStart(6, "0")} latency_ms=0.42 status=200`
    );
  }
  fs.writeFileSync(path.join(root, "large.log"), logLines.join("\n") + "\n");

  // 500-line file for edit_file diff benchmark
  const medLines = [];
  for (let i = 1; i <= 500; i++) {
    medLines.push(`pub fn step_${String(i).padStart(3, "0")}(v: usize) -> usize { v + ${i} }`);
  }
  fs.writeFileSync(path.join(root, "medium.rs"), medLines.join("\n") + "\n");

  // Sub-tree directory with 100 files (for bounded apples-to-apples directory_tree)
  return { root: fs.realpathSync(root), numFiles: created };
}

class McpClient {
  constructor(command, args) {
    this.child = spawn(command, args, {
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.nextId = 1;
    this.pending = new Map();
    this.stderr = "";

    this.child.stderr.on("data", (chunk) => {
      this.stderr += chunk.toString();
    });

    const rl = readline.createInterface({ input: this.child.stdout });
    rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg;
      try {
        msg = JSON.parse(trimmed);
      } catch {
        return;
      }
      if (msg.id != null && this.pending.has(msg.id)) {
        const { resolve } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        resolve(msg);
      }
    });

    this.child.on("exit", (code) => {
      for (const { reject } of this.pending.values()) {
        reject(new Error(`Server exited prematurely (code=${code}): ${this.stderr}`));
      }
      this.pending.clear();
    });
  }

  request(method, params) {
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params });
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.child.stdin.write(payload + "\n");
    });
  }

  notify(method, params) {
    const payload = JSON.stringify({ jsonrpc: "2.0", method, params });
    this.child.stdin.write(payload + "\n");
  }

  async close() {
    this.child.stdin.end();
    await new Promise((resolve) => {
      this.child.once("exit", resolve);
      setTimeout(() => {
        this.child.kill();
        resolve();
      }, 2000);
    });
  }
}

function measurePeakRssMb(command, args, root) {
  const sampleFile = path.join(root, "pkg_00", "mod_00", "file_000.rs");
  const input =
    JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "bench", version: "1.0.0" },
      },
    }) +
    "\n" +
    JSON.stringify({
      jsonrpc: "2.0",
      id: 2,
      method: "tools/call",
      params: { name: "read_text_file", arguments: { path: sampleFile } },
    }) +
    "\n";

  const isMac = process.platform === "darwin";
  const timeArgs = isMac ? ["-l", command, ...args] : ["-v", command, ...args];
  const res = spawnSync("/usr/bin/time", timeArgs, { input, encoding: "utf8" });
  const stderr = res.stderr || "";
  if (isMac) {
    const m = stderr.match(/(\d+)\s+maximum resident set size/);
    if (m) return Number((parseInt(m[1], 10) / (1024 * 1024)).toFixed(2));
  } else {
    const m = stderr.match(/Maximum resident set size \(kbytes\):\s*(\d+)/);
    if (m) return Number((parseInt(m[1], 10) / 1024).toFixed(2));
  }
  return 0;
}

function summarize(samplesMs) {
  const sorted = [...samplesMs].sort((a, b) => a - b);
  const pct = (p) => {
    const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(sorted.length * p) - 1));
    return sorted[idx];
  };
  const avg = samplesMs.reduce((a, b) => a + b, 0) / samplesMs.length;
  return {
    p50_ms: Number(pct(0.5).toFixed(3)),
    p95_ms: Number(pct(0.95).toFixed(3)),
    p99_ms: Number(pct(0.99).toFixed(3)),
    avg_ms: Number(avg.toFixed(3)),
    ops_per_sec: Number((1000 / avg).toFixed(1)),
  };
}

async function benchColdStart(command, args, iters) {
  // 1 warmup launch to avoid first-execution OS cache / AMFI skew
  {
    const c = new McpClient(command, args);
    await c.request("initialize", {
      protocolVersion: "2024-11-05",
      capabilities: {},
      clientInfo: { name: "bench", version: "1.0.0" },
    });
    await c.request("tools/list", {});
    await c.close();
  }

  const samples = [];
  for (let i = 0; i < iters; i++) {
    const t0 = performance.now();
    const c = new McpClient(command, args);
    await c.request("initialize", {
      protocolVersion: "2024-11-05",
      capabilities: {},
      clientInfo: { name: "bench", version: "1.0.0" },
    });
    await c.request("tools/list", {});
    const dt = performance.now() - t0;
    await c.close();
    samples.push(dt);
  }
  return summarize(samples);
}

async function benchSuite(label, command, args, root) {
  const cold = await benchColdStart(command, args, 15);

  const client = new McpClient(command, args);
  await client.request("initialize", {
    protocolVersion: "2024-11-05",
    capabilities: {},
    clientInfo: { name: "bench", version: "1.0.0" },
  });
  client.notify("notifications/initialized", {});

  const smallFile = path.join(root, "pkg_00", "mod_00", "file_000.rs");
  const bigLog = path.join(root, "large.log");
  const mediumFile = path.join(root, "medium.rs");
  const writeTarget = path.join(root, `scratch_${label.replace(/\W+/g, "_")}.txt`);
  const subTreeDir = path.join(root, "pkg_00"); // 100 files in 10 subdirs
  const batchPaths = [];
  for (let i = 0; i < 10; i++) {
    batchPaths.push(path.join(root, "pkg_00", "mod_00", `file_${String(i).padStart(3, "0")}.rs`));
    batchPaths.push(path.join(root, "pkg_01", "mod_00", `file_${String(i).padStart(3, "0")}.rs`));
  }

  const cases = [
    {
      name: "read_text_file (small ~1 KB)",
      tool: "read_text_file",
      iters: 200,
      args: () => ({ path: smallFile }),
    },
    {
      name: "read_text_file (2 MiB, head=25)",
      tool: "read_text_file",
      iters: 100,
      args: () => ({ path: bigLog, head: 25 }),
    },
    {
      name: "read_text_file (2 MiB, tail=25)",
      tool: "read_text_file",
      iters: 100,
      args: () => ({ path: bigLog, tail: 25 }),
    },
    {
      name: "read_text_file (2 MiB, full)",
      tool: "read_text_file",
      iters: 40,
      args: () => ({ path: bigLog }),
    },
    {
      name: "read_multiple_files (20 files)",
      tool: "read_multiple_files",
      iters: 60,
      args: () => ({ paths: batchPaths }),
    },
    {
      name: "edit_file (500 lines, dryRun)",
      tool: "edit_file",
      iters: 60,
      args: () => ({
        path: mediumFile,
        edits: [
          {
            oldText: "pub fn step_250(v: usize) -> usize { v + 250 }",
            newText: "pub fn step_250(v: usize) -> usize { v + 999 }",
          },
        ],
        dryRun: true,
      }),
    },
    {
      name: "write_file (small overwrite)",
      tool: "write_file",
      iters: 50,
      args: () => ({
        path: writeTarget,
        content: "fn bench() { println!(\"hello\"); }\n",
      }),
    },
    {
      name: "list_directory (root)",
      tool: "list_directory",
      iters: 100,
      args: () => ({ path: root }),
    },
    {
      name: "get_file_info (stat)",
      tool: "get_file_info",
      iters: 100,
      args: () => ({ path: bigLog }),
    },
    {
      name: "directory_tree (100 files)",
      tool: "directory_tree",
      iters: 40,
      args: () => ({ path: subTreeDir }),
    },
    {
      name: "search_files (2,000 files, excl nm)",
      tool: "search_files",
      iters: 20,
      args: () => ({
        path: root,
        pattern: "*file_007.rs",
        excludePatterns: ["node_modules", ".git"],
      }),
    },
    {
      name: "search_files (default, w/ nm+.git)",
      tool: "search_files",
      iters: 15,
      args: () => ({
        path: root,
        pattern: "*file_007.rs",
      }),
    },
  ];

  const results = { cold_start: cold };

  for (const tc of cases) {
    // 2 warmup calls
    for (let w = 0; w < 2; w++) {
      const resp = await client.request("tools/call", {
        name: tc.tool,
        arguments: tc.args(),
      });
      if (resp.error || resp.result?.isError) {
        throw new Error(`[${label}] Warmup failed for ${tc.name}: ${JSON.stringify(resp)}`);
      }
    }

    const samples = [];
    for (let i = 0; i < tc.iters; i++) {
      const t0 = performance.now();
      const resp = await client.request("tools/call", {
        name: tc.tool,
        arguments: tc.args(),
      });
      const dt = performance.now() - t0;
      if (resp.error || resp.result?.isError) {
        throw new Error(`[${label}] Failed for ${tc.name}: ${JSON.stringify(resp)}`);
      }
      samples.push(dt);
    }
    results[tc.name] = summarize(samples);
  }

  await client.close();
  const peakRssMb = measurePeakRssMb(command, args, root);

  return {
    label,
    peak_rss_mb: peakRssMb,
    benchmarks: results,
  };
}

async function main() {
  const args = parseArgs(process.argv);
  const rustBin = args["rust-bin"] || path.resolve("target/release/mcp-filesystem-rs");
  const nodeEntry = args["node-entry"];

  if (!fs.existsSync(rustBin)) {
    console.error(`Rust binary not found at ${rustBin}`);
    process.exit(1);
  }
  if (!nodeEntry || !fs.existsSync(nodeEntry)) {
    console.error(`Node server entry not found. Pass --node-entry /path/to/dist/index.js`);
    process.exit(1);
  }

  const fixture = createFixture();
  try {
    console.log(
      `Fixture: ${fixture.root} (2,000 source files + 500 gitignored node_modules files + 2 MiB log)\n`
    );

    const nodeRes = await benchSuite("Node (@mcp/server-filesystem)", process.execPath, [nodeEntry, fixture.root], fixture.root);
    const rustRes = await benchSuite("Rust (mcp-filesystem-rs)", rustBin, [fixture.root], fixture.root);

    console.log(
      `${"Benchmark".padEnd(38)} | ${"Node p50".padStart(10)} | ${"Rust p50".padStart(10)} | ${"Speedup".padStart(9)} | ${"Node p95".padStart(10)} | ${"Rust p95".padStart(10)}`
    );
    console.log("-".repeat(102));

    for (const name of Object.keys(nodeRes.benchmarks)) {
      const n = nodeRes.benchmarks[name];
      const r = rustRes.benchmarks[name];
      const ratio = n.p50_ms / Math.max(r.p50_ms, 0.001);
      const speedup = ratio >= 1 ? `${ratio.toFixed(1)}x faster` : `${(1 / ratio).toFixed(1)}x slower`;
      console.log(
        `${name.padEnd(38)} | ${(n.p50_ms.toFixed(2) + "ms").padStart(10)} | ${(r.p50_ms.toFixed(2) + "ms").padStart(10)} | ${speedup.padStart(9)} | ${(n.p95_ms.toFixed(2) + "ms").padStart(10)} | ${(r.p95_ms.toFixed(2) + "ms").padStart(10)}`
      );
    }

    console.log("-".repeat(102));
    console.log(
      `Peak RSS Memory:  Node = ${nodeRes.peak_rss_mb} MB   |   Rust = ${rustRes.peak_rss_mb} MB   (${(nodeRes.peak_rss_mb / Math.max(rustRes.peak_rss_mb, 0.1)).toFixed(1)}x lower)`
    );

    if (args["json-out"]) {
      fs.writeFileSync(
        args["json-out"],
        JSON.stringify({ node: nodeRes, rust: rustRes }, null, 2)
      );
      console.log(`\nSaved JSON results to ${args["json-out"]}`);
    }
  } finally {
    fs.rmSync(fixture.root, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
