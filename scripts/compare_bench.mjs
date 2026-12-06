#!/usr/bin/env node
/**
 * Comprehensive head-to-head benchmark:
 *   @modelcontextprotocol/server-filesystem (Node.js) vs mcp-filesystem-rs (Rust)
 *
 * Covers:
 *   - Cold start (initialize + tools/list)
 *   - Peak RSS memory under real workload (10k search + 2 MiB media + 5k-line edit)
 *   - Rotating small reads, 2 MiB head/tail/full reads, 2 MiB base64 media read
 *   - Write, append, copy+move, 5,000-line real edit_file (dryRun: false)
 *   - Directory listing, list_directory_with_sizes, directory_tree, get_file_info
 *   - 10,000-file search_files (apples-to-apples excluded & default .gitignore)
 *   - Concurrency: 32-way parallel read burst & head-of-line blocking (reads during 10k search)
 *   - Real agent workflow: "Find symbol across 1,000 files" (Node search+batch-read vs Rust grep_files)
 *   - Streamable HTTP (--transport streamable-http): sequential + 16-way concurrent POST /mcp
 *
 * Usage:
 *   node scripts/compare_bench.mjs \
 *     --rust-bin ./target/release/mcp-filesystem-rs \
 *     --node-entry /path/to/@modelcontextprotocol/server-filesystem/dist/index.js \
 *     [--json-out /tmp/results.json]
 */

import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { performance } from "node:perf_hooks";

function parseArgs(argv) {
  const args = {};
  for (let i = 2; i < argv.length; i++) {
    const key = argv[i];
    if (key.startsWith("--")) {
      if (i + 1 < argv.length && !argv[i + 1].startsWith("--")) {
        args[key.slice(2)] = argv[++i];
      } else {
        args[key.slice(2)] = "true";
      }
    }
  }
  return args;
}

function createFixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mcp-fs-real-"));
  fs.mkdirSync(path.join(root, ".git"), { recursive: true });
  fs.writeFileSync(path.join(root, ".gitignore"), "node_modules/\n");

  // 10,000 nested source files (50 packages x 20 modules x 10 files)
  let created = 0;
  const rotatingSampleFiles = [];
  for (let pkg = 0; pkg < 50; pkg++) {
    for (let mod = 0; mod < 20; mod++) {
      const dir = path.join(
        root,
        `pkg_${String(pkg).padStart(2, "0")}`,
        `mod_${String(mod).padStart(2, "0")}`
      );
      fs.mkdirSync(dir, { recursive: true });
      for (let f = 0; f < 10; f++) {
        const marker = created % 250 === 0 ? "NEEDLE_TOKEN_42" : "regular_symbol";
        const body = `// Package ${pkg} / Module ${mod} / File ${f}\npub fn handler_${created}(x: u64) -> u64 {\n    let tag = "${marker}";\n    x.wrapping_mul(31).wrapping_add(tag.len() as u64 + ${created})\n}\n`.repeat(5);
        const fp = path.join(dir, `file_${String(f).padStart(3, "0")}.rs`);
        fs.writeFileSync(fp, body);
        if (rotatingSampleFiles.length < 100 && f === 0) {
          rotatingSampleFiles.push(fp);
        }
        created++;
      }
    }
  }

  // 2,500 gitignored files under node_modules
  for (let d = 0; d < 25; d++) {
    const nm = path.join(root, "node_modules", `dep_${String(d).padStart(2, "0")}`);
    fs.mkdirSync(nm, { recursive: true });
    for (let i = 0; i < 100; i++) {
      fs.writeFileSync(
        path.join(nm, `mod_${String(i).padStart(3, "0")}.js`),
        "export const x = 'NEEDLE_TOKEN_42';\n"
      );
    }
  }

  // 2 MiB log file (~32,000 lines)
  const logLines = [];
  for (let i = 0; i < 32_000; i++) {
    logLines.push(
      `2026-12-06T21:00:00Z INFO request_id=${String(i).padStart(6, "0")} latency_ms=0.42 status=200`
    );
  }
  fs.writeFileSync(path.join(root, "large.log"), logLines.join("\n") + "\n");

  // 5,000-line code file (~330 KB) for heavy real edit_file
  const codeLines = [];
  for (let i = 1; i <= 5_000; i++) {
    codeLines.push(
      `pub fn compute_step_${String(i).padStart(4, "0")}(v: usize) -> usize { v.wrapping_add(${i}) }`
    );
  }
  fs.writeFileSync(path.join(root, "huge_code.rs"), codeLines.join("\n") + "\n");

  // 2 MiB PNG-headered binary media asset for read_media_file
  const mediaBuf = Buffer.alloc(2 * 1024 * 1024);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(mediaBuf, 0);
  for (let i = 8; i < mediaBuf.length; i += 257) {
    mediaBuf[i] = i & 0xff;
  }
  fs.writeFileSync(path.join(root, "asset.png"), mediaBuf);

  const realRoot = fs.realpathSync(root);
  const realRotating = rotatingSampleFiles.map((p) =>
    path.join(realRoot, path.relative(root, p))
  );
  return { root: realRoot, numFiles: created, rotatingSampleFiles: realRotating };
}

class McpStdioClient {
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
    ops_per_sec: Number((1000 / Math.max(avg, 0.0001)).toFixed(1)),
  };
}

function measurePeakRssUnderLoadMb(command, args, root) {
  const bigLog = path.join(root, "large.log");
  const media = path.join(root, "asset.png");
  const hugeCode = path.join(root, "huge_code.rs");

  const msgs = [
    {
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "rss", version: "1.0.0" },
      },
    },
    {
      jsonrpc: "2.0",
      id: 2,
      method: "tools/call",
      params: {
        name: "search_files",
        arguments: {
          path: root,
          pattern: "**/*file_007.rs",
          excludePatterns: ["node_modules", ".git"],
        },
      },
    },
    {
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: { name: "read_text_file", arguments: { path: bigLog } },
    },
    {
      jsonrpc: "2.0",
      id: 4,
      method: "tools/call",
      params: { name: "read_media_file", arguments: { path: media } },
    },
    {
      jsonrpc: "2.0",
      id: 5,
      method: "tools/call",
      params: {
        name: "edit_file",
        arguments: {
          path: hugeCode,
          edits: [
            {
              oldText: "pub fn compute_step_2500(v: usize) -> usize { v.wrapping_add(2500) }",
              newText: "pub fn compute_step_2500(v: usize) -> usize { v.wrapping_add(9999) }",
            },
          ],
          dryRun: true,
        },
      },
    },
  ];
  const input = msgs.map((m) => JSON.stringify(m)).join("\n") + "\n";

  const isMac = process.platform === "darwin";
  const timeArgs = isMac ? ["-l", command, ...args] : ["-v", command, ...args];
  const res = spawnSync("/usr/bin/time", timeArgs, {
    input,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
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

async function benchColdStart(command, args, iters) {
  // 1 warmup launch
  {
    const c = new McpStdioClient(command, args);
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
    const c = new McpStdioClient(command, args);
    await c.request("initialize", {
      protocolVersion: "2024-11-05",
      capabilities: {},
      clientInfo: { name: "bench", version: "1.0.0" },
    });
    await c.request("tools/list", {});
    samples.push(performance.now() - t0);
    await c.close();
  }
  return summarize(samples);
}

async function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

function httpPostMcp(port, bodyObj) {
  const payload = Buffer.from(JSON.stringify(bodyObj));
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port,
        path: "/mcp",
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Accept: "application/json, text/event-stream",
          "Content-Length": payload.length,
        },
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          const text = Buffer.concat(chunks).toString("utf8");
          if (res.statusCode !== 200) {
            return reject(new Error(`HTTP ${res.statusCode}: ${text}`));
          }
          // Handle both direct application/json and SSE `data: ...` framing
          if (res.headers["content-type"]?.includes("text/event-stream")) {
            const dataLine = text
              .split("\n")
              .find((l) => l.startsWith("data:"));
            if (!dataLine) return reject(new Error(`Empty SSE stream: ${text}`));
            return resolve(JSON.parse(dataLine.slice(5).trim()));
          }
          resolve(JSON.parse(text));
        });
      }
    );
    req.on("error", reject);
    req.write(payload);
    req.end();
  });
}

async function waitForHttpReady(port, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      await httpPostMcp(port, {
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {
          protocolVersion: "2024-11-05",
          capabilities: {},
          clientInfo: { name: "probe", version: "1.0.0" },
        },
      });
      return;
    } catch {
      await new Promise((r) => setTimeout(r, 40));
    }
  }
  throw new Error(`HTTP server on port ${port} did not become ready in ${timeoutMs}ms`);
}

async function benchHttp(label, command, baseArgs, root, sampleFiles) {
  const port = await getFreePort();
  const env = { ...process.env, HOST: "127.0.0.1", PORT: String(port) };
  const child = spawn(command, [...baseArgs, "--transport", "streamable-http", root], {
    stdio: ["ignore", "pipe", "pipe"],
    env,
  });

  let stderr = "";
  child.stderr.on("data", (d) => (stderr += d.toString()));

  try {
    await waitForHttpReady(port);

    // Sequential POST /mcp read_text_file (40 iters)
    for (let w = 0; w < 3; w++) {
      await httpPostMcp(port, {
        jsonrpc: "2.0",
        id: 10 + w,
        method: "tools/call",
        params: { name: "read_text_file", arguments: { path: sampleFiles[w] } },
      });
    }

    const seqSamples = [];
    for (let i = 0; i < 40; i++) {
      const t0 = performance.now();
      const resp = await httpPostMcp(port, {
        jsonrpc: "2.0",
        id: 100 + i,
        method: "tools/call",
        params: {
          name: "read_text_file",
          arguments: { path: sampleFiles[i % sampleFiles.length] },
        },
      });
      seqSamples.push(performance.now() - t0);
      if (resp.error || resp.result?.isError) {
        throw new Error(`[${label} HTTP] call failed: ${JSON.stringify(resp)}`);
      }
    }

    // 16-way concurrent POST /mcp burst (10 batches)
    const burstWallSamples = [];
    for (let b = 0; b < 10; b++) {
      const t0 = performance.now();
      await Promise.all(
        Array.from({ length: 16 }, (_, j) =>
          httpPostMcp(port, {
            jsonrpc: "2.0",
            id: 1000 + b * 16 + j,
            method: "tools/call",
            params: {
              name: "read_text_file",
              arguments: { path: sampleFiles[(b * 16 + j) % sampleFiles.length] },
            },
          })
        )
      );
      burstWallSamples.push(performance.now() - t0);
    }

    return {
      http_seq_read: summarize(seqSamples),
      http_16x_burst_wall: summarize(burstWallSamples),
    };
  } catch (err) {
    throw new Error(`[${label} HTTP] ${err.message}\nstderr: ${stderr}`);
  } finally {
    child.kill();
    await new Promise((r) => child.once("exit", r));
  }
}

async function benchSuite(label, isRust, command, args, fixture, runHttp) {
  const { root, rotatingSampleFiles } = fixture;
  const cold = await benchColdStart(command, [...args, root], 12);
  const peakRssUnderLoadMb = measurePeakRssUnderLoadMb(command, [...args, root], root);

  const client = new McpStdioClient(command, [...args, root]);
  await client.request("initialize", {
    protocolVersion: "2024-11-05",
    capabilities: {},
    clientInfo: { name: "bench", version: "1.0.0" },
  });
  client.notify("notifications/initialized", {});

  const bigLog = path.join(root, "large.log");
  const hugeCode = path.join(root, `huge_code_${label.replace(/\W+/g, "_")}.rs`);
  fs.copyFileSync(path.join(root, "huge_code.rs"), hugeCode);
  const mediaFile = path.join(root, "asset.png");
  const subTreeDir = path.join(root, "pkg_00"); // 200 files in 20 subdirs
  const writeTarget = path.join(root, `scratch_w_${label.replace(/\W+/g, "_")}.txt`);
  const appendTarget = path.join(root, `scratch_a_${label.replace(/\W+/g, "_")}.log`);
  const copySrc = rotatingSampleFiles[0];
  let copyCounter = 0;
  let editFlip = false;
  let rotIdx = 0;

  const batch20 = rotatingSampleFiles.slice(0, 20);

  const cases = [
    {
      name: "read_text_file (100 rotating ~1 KB)",
      tool: "read_text_file",
      iters: 150,
      args: () => ({ path: rotatingSampleFiles[rotIdx++ % rotatingSampleFiles.length] }),
    },
    {
      name: "read_text_file (2 MiB, head=25)",
      tool: "read_text_file",
      iters: 80,
      args: () => ({ path: bigLog, head: 25 }),
    },
    {
      name: "read_text_file (2 MiB, tail=25)",
      tool: "read_text_file",
      iters: 80,
      args: () => ({ path: bigLog, tail: 25 }),
    },
    {
      name: "read_text_file (2 MiB, full)",
      tool: "read_text_file",
      iters: 30,
      args: () => ({ path: bigLog }),
    },
    {
      name: "read_media_file (2 MiB PNG->b64)",
      tool: "read_media_file",
      iters: 25,
      args: () => ({ path: mediaFile }),
    },
    {
      name: "read_multiple_files (20 files)",
      tool: "read_multiple_files",
      iters: 40,
      args: () => ({ paths: batch20 }),
    },
    {
      name: "write_file (small overwrite)",
      tool: "write_file",
      iters: 40,
      args: () => ({
        path: writeTarget,
        content: "fn bench() { println!(\"hello\"); }\n",
      }),
    },
    {
      name: "append_file (log line)",
      tool: "append_file",
      iters: 50,
      args: () => ({
        path: appendTarget,
        content: "2026-12-06T22:00:00Z INFO event=append\n",
      }),
    },
    {
      name: "edit_file (5,000 lines, REAL write)",
      tool: "edit_file",
      iters: 25,
      args: () => {
        const a = "pub fn compute_step_2500(v: usize) -> usize { v.wrapping_add(2500) }";
        const b = "pub fn compute_step_2500(v: usize) -> usize { v.wrapping_add(9999) }";
        editFlip = !editFlip;
        return {
          path: hugeCode,
          edits: [{ oldText: editFlip ? a : b, newText: editFlip ? b : a }],
          dryRun: false,
        };
      },
    },
    {
      name: "list_directory_with_sizes (root)",
      tool: "list_directory_with_sizes",
      iters: 60,
      args: () => ({ path: root, sortBy: "size" }),
    },
    {
      name: "get_file_info (stat)",
      tool: "get_file_info",
      iters: 80,
      args: () => ({ path: bigLog }),
    },
    {
      name: "directory_tree (200 files, depth=3)",
      tool: "directory_tree",
      iters: 30,
      args: () => ({ path: subTreeDir, depth: 3 }),
    },
    {
      name: "search_files (10k files, excl nm)",
      tool: "search_files",
      iters: 8,
      args: () => ({
        path: root,
        pattern: "**/*file_007.rs",
        excludePatterns: ["node_modules", ".git"],
      }),
    },
    {
      name: "search_files (12.5k default w/ nm)",
      tool: "search_files",
      iters: 6,
      args: () => ({
        path: root,
        pattern: "**/*file_007.rs",
      }),
    },
  ];

  const results = { cold_start: cold };

  for (const tc of cases) {
    // 2 warmups (skip warmup flip mismatch on edit_file by running even count)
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
      samples.push(performance.now() - t0);
      if (resp.error || resp.result?.isError) {
        throw new Error(`[${label}] Failed for ${tc.name}: ${JSON.stringify(resp)}`);
      }
    }
    results[tc.name] = summarize(samples);
  }

  // copy_file + move_file paired benchmark (30 iters)
  {
    const copyMoveSamples = [];
    for (let i = 0; i < 30; i++) {
      const id = copyCounter++;
      const cpDst = path.join(root, `tmp_cp_${label.replace(/\W+/g, "_")}_${id}.rs`);
      const mvDst = path.join(root, `tmp_mv_${label.replace(/\W+/g, "_")}_${id}.rs`);
      const t0 = performance.now();
      const r1 = await client.request("tools/call", {
        name: "copy_file",
        arguments: { source: copySrc, destination: cpDst },
      });
      const r2 = await client.request("tools/call", {
        name: "move_file",
        arguments: { source: cpDst, destination: mvDst },
      });
      copyMoveSamples.push(performance.now() - t0);
      if (r1.error || r1.result?.isError || r2.error || r2.result?.isError) {
        throw new Error(`[${label}] copy+move failed`);
      }
      fs.rmSync(mvDst, { force: true });
    }
    results["copy_file + move_file (pair)"] = summarize(copyMoveSamples);
  }

  // Concurrency 1: 32-way parallel read_text_file burst over stdio (15 bursts)
  {
    const burstWall = [];
    for (let b = 0; b < 15; b++) {
      const t0 = performance.now();
      await Promise.all(
        Array.from({ length: 32 }, (_, j) =>
          client.request("tools/call", {
            name: "read_text_file",
            arguments: { path: rotatingSampleFiles[(b * 32 + j) % rotatingSampleFiles.length] },
          })
        )
      );
      burstWall.push(performance.now() - t0);
    }
    results["stdio 32x concurrent reads (wall)"] = summarize(burstWall);
  }

  // Concurrency 2: Head-of-line blocking — measure small read latency WHILE a 10k search is running
  {
    const holReadLatencies = [];
    for (let round = 0; round < 5; round++) {
      const searchPromise = client.request("tools/call", {
        name: "search_files",
        arguments: {
          path: root,
          pattern: "**/*file_009.rs",
          excludePatterns: ["node_modules", ".git"],
        },
      });
      // Immediately launch 10 small reads behind the heavy search
      const readPromises = Array.from({ length: 10 }, (_, j) => {
        const t0 = performance.now();
        return client
          .request("tools/call", {
            name: "read_text_file",
            arguments: { path: rotatingSampleFiles[(round * 10 + j) % rotatingSampleFiles.length] },
          })
          .then((resp) => {
            if (resp.error || resp.result?.isError) throw new Error("HOL read failed");
            return performance.now() - t0;
          });
      });
      const [dts] = await Promise.all([Promise.all(readPromises), searchPromise]);
      holReadLatencies.push(...dts);
    }
    results["HOL: read latency DURING 10k search"] = summarize(holReadLatencies);
  }

  // Real agent workflow: "Find symbol NEEDLE_TOKEN_42 across 1,000 files (pkg_00..04)"
  {
    const fivePkgs = [0, 1, 2, 3, 4].map((i) => path.join(root, `pkg_${String(i).padStart(2, "0")}`));
    const wfSamples = [];
    for (let round = 0; round < 5; round++) {
      const t0 = performance.now();
      if (isRust) {
        // Single grep_files per pkg (5 calls across 1,000 files)
        await Promise.all(
          fivePkgs.map((p) =>
            client.request("tools/call", {
              name: "grep_files",
              arguments: { path: p, query: "NEEDLE_TOKEN_42", fixedStrings: true },
            })
          )
        );
      } else {
        // Node has no grep_files: search_files to enumerate, then read_multiple_files in chunks of 50
        const searchResps = await Promise.all(
          fivePkgs.map((p) =>
            client.request("tools/call", {
              name: "search_files",
              arguments: { path: p, pattern: "**/*.rs" },
            })
          )
        );
        const allFiles = searchResps
          .flatMap((r) => (r.result?.content?.[0]?.text || "").split("\n"))
          .filter((l) => l.endsWith(".rs"));
        for (let i = 0; i < allFiles.length; i += 50) {
          const chunk = allFiles.slice(i, i + 50);
          const resp = await client.request("tools/call", {
            name: "read_multiple_files",
            arguments: { paths: chunk },
          });
          // Simulate client scanning returned text for token
          const txt = resp.result?.content?.[0]?.text || "";
          txt.includes("NEEDLE_TOKEN_42");
        }
      }
      wfSamples.push(performance.now() - t0);
    }
    results["Workflow: find symbol in 1,000 files"] = summarize(wfSamples);
  }

  await client.close();

  if (runHttp) {
    const httpRes = await benchHttp(label, command, args, root, rotatingSampleFiles);
    results["HTTP POST /mcp sequential read"] = httpRes.http_seq_read;
    results["HTTP POST /mcp 16x concurrent (wall)"] = httpRes.http_16x_burst_wall;
  }

  return {
    label,
    peak_rss_under_load_mb: peakRssUnderLoadMb,
    benchmarks: results,
  };
}

async function main() {
  const args = parseArgs(process.argv);
  const rustBin = args["rust-bin"] || path.resolve("target/release/mcp-filesystem-rs");
  const nodeEntry = args["node-entry"];
  const skipHttp = args["skip-http"] === "true";
  const onlyHttp = args["only-http"] === "true";

  if (!fs.existsSync(rustBin)) {
    console.error(`Rust binary not found at ${rustBin}`);
    process.exit(1);
  }
  if (!nodeEntry || !fs.existsSync(nodeEntry)) {
    console.error(`Node server entry not found. Pass --node-entry /path/to/dist/index.js`);
    process.exit(1);
  }

  console.log("Creating 10,000-file monorepo fixture (+2,500 node_modules + 2 MiB log/PNG + 5k-line code)...");
  const tFix = performance.now();
  const fixture = createFixture();
  console.log(`Fixture ready at ${fixture.root} in ${((performance.now() - tFix) / 1000).toFixed(2)}s\n`);

  try {
    if (onlyHttp) {
      const nodeHttp = await benchHttp("Node (@mcp/server-filesystem)", process.execPath, [nodeEntry], fixture.root, fixture.rotatingSampleFiles);
      const rustHttp = await benchHttp("Rust (mcp-filesystem-rs)", rustBin, [], fixture.root, fixture.rotatingSampleFiles);
      const rows = [
        ["HTTP POST /mcp sequential read", nodeHttp.http_seq_read, rustHttp.http_seq_read],
        ["HTTP POST /mcp 16x concurrent (wall)", nodeHttp.http_16x_burst_wall, rustHttp.http_16x_burst_wall],
      ];
      console.log(
        `${"Benchmark".padEnd(38)} | ${"Node p50".padStart(10)} | ${"Rust p50".padStart(10)} | ${"Speedup".padStart(12)} | ${"Node p95".padStart(10)} | ${"Rust p95".padStart(10)}`
      );
      console.log("-".repeat(105));
      for (const [name, n, r] of rows) {
        const ratio = n.p50_ms / Math.max(r.p50_ms, 0.001);
        const speedup = ratio >= 1 ? `${ratio.toFixed(1)}x faster` : `${(1 / ratio).toFixed(1)}x slower`;
        console.log(
          `${name.padEnd(38)} | ${(n.p50_ms.toFixed(2) + "ms").padStart(10)} | ${(r.p50_ms.toFixed(2) + "ms").padStart(10)} | ${speedup.padStart(12)} | ${(n.p95_ms.toFixed(2) + "ms").padStart(10)} | ${(r.p95_ms.toFixed(2) + "ms").padStart(10)}`
        );
      }
      if (args["json-out"]) {
        fs.writeFileSync(args["json-out"], JSON.stringify({ node: nodeHttp, rust: rustHttp }, null, 2));
      }
      return;
    }

    const nodeRes = await benchSuite(
      "Node (@mcp/server-filesystem)",
      false,
      process.execPath,
      [nodeEntry],
      fixture,
      !skipHttp
    );
    const rustRes = await benchSuite(
      "Rust (mcp-filesystem-rs)",
      true,
      rustBin,
      [],
      fixture,
      !skipHttp
    );

    console.log(
      `${"Benchmark".padEnd(38)} | ${"Node p50".padStart(10)} | ${"Rust p50".padStart(10)} | ${"Speedup".padStart(12)} | ${"Node p95".padStart(10)} | ${"Rust p95".padStart(10)}`
    );
    console.log("-".repeat(105));

    for (const name of Object.keys(nodeRes.benchmarks)) {
      const n = nodeRes.benchmarks[name];
      const r = rustRes.benchmarks[name];
      const ratio = n.p50_ms / Math.max(r.p50_ms, 0.001);
      const speedup = ratio >= 1 ? `${ratio.toFixed(1)}x faster` : `${(1 / ratio).toFixed(1)}x slower`;
      console.log(
        `${name.padEnd(38)} | ${(n.p50_ms.toFixed(2) + "ms").padStart(10)} | ${(r.p50_ms.toFixed(2) + "ms").padStart(10)} | ${speedup.padStart(12)} | ${(n.p95_ms.toFixed(2) + "ms").padStart(10)} | ${(r.p95_ms.toFixed(2) + "ms").padStart(10)}`
      );
    }

    console.log("-".repeat(105));
    const rssRatio = nodeRes.peak_rss_under_load_mb / Math.max(rustRes.peak_rss_under_load_mb, 0.1);
    console.log(
      `Peak RSS Under Load:  Node = ${nodeRes.peak_rss_under_load_mb} MB   |   Rust = ${rustRes.peak_rss_under_load_mb} MB   (${rssRatio.toFixed(1)}x lower)`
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
