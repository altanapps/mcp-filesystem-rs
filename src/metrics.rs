use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

const MAX_SAMPLES_PER_TOOL: usize = 4096;

#[derive(Debug, Default)]
struct ToolStatsAcc {
    calls: u64,
    errors: u64,
    cancelled: u64,
    bytes_processed: u64,
    total_duration_us: u128,
    min_us: u64,
    max_us: u64,
    samples_us: VecDeque<u64>,
}

impl ToolStatsAcc {
    fn record(&mut self, duration: Duration, bytes: u64, is_error: bool, is_cancelled: bool) {
        let us = duration.as_micros().min(u64::MAX as u128) as u64;
        self.calls += 1;
        if is_error {
            self.errors += 1;
        }
        if is_cancelled {
            self.cancelled += 1;
        }
        self.bytes_processed += bytes;
        self.total_duration_us += us as u128;

        if self.calls == 1 || us < self.min_us {
            self.min_us = us;
        }
        if us > self.max_us {
            self.max_us = us;
        }

        if self.samples_us.len() >= MAX_SAMPLES_PER_TOOL {
            self.samples_us.pop_front();
        }
        self.samples_us.push_back(us);
    }

    fn snapshot(&self) -> ToolMetricsSnapshot {
        let mut sorted: Vec<u64> = self.samples_us.iter().copied().collect();
        sorted.sort_unstable();

        let p50_ms = percentile(&sorted, 0.50) as f64 / 1000.0;
        let p95_ms = percentile(&sorted, 0.95) as f64 / 1000.0;
        let p99_ms = percentile(&sorted, 0.99) as f64 / 1000.0;
        let avg_ms = if self.calls > 0 {
            (self.total_duration_us as f64 / self.calls as f64) / 1000.0
        } else {
            0.0
        };

        ToolMetricsSnapshot {
            calls: self.calls,
            errors: self.errors,
            cancelled: self.cancelled,
            bytes_processed: self.bytes_processed,
            min_ms: round3(self.min_us as f64 / 1000.0),
            avg_ms: round3(avg_ms),
            p50_ms: round3(p50_ms),
            p95_ms: round3(p95_ms),
            p99_ms: round3(p99_ms),
            max_ms: round3(self.max_us as f64 / 1000.0),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolMetricsSnapshot {
    pub calls: u64,
    pub errors: u64,
    pub cancelled: u64,
    pub bytes_processed: u64,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsReport {
    pub uptime_ms: u64,
    pub total_calls: u64,
    pub total_errors: u64,
    pub tools: BTreeMap<String, ToolMetricsSnapshot>,
}

/// Thread-safe per-tool latency and throughput telemetry collector.
pub struct MetricsRegistry {
    started_at: Instant,
    log_stderr: bool,
    inner: Mutex<HashMap<String, ToolStatsAcc>>,
}

impl MetricsRegistry {
    pub fn new(log_stderr: bool) -> Self {
        Self {
            started_at: Instant::now(),
            log_stderr,
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn record(
        &self,
        tool: &str,
        duration: Duration,
        bytes: u64,
        is_error: bool,
        is_cancelled: bool,
    ) {
        {
            let mut guard = self.inner.lock().expect("metrics mutex poisoned");
            guard.entry(tool.to_string()).or_default().record(
                duration,
                bytes,
                is_error,
                is_cancelled,
            );
        }

        if self.log_stderr {
            let status = if is_cancelled {
                "cancelled"
            } else if is_error {
                "error"
            } else {
                "ok"
            };
            let ms = round3(duration.as_secs_f64() * 1000.0);
            eprintln!(
                "{{\"event\":\"mcp_tool_call\",\"tool\":\"{}\",\"status\":\"{}\",\"duration_ms\":{},\"bytes\":{}}}",
                tool, status, ms, bytes
            );
        }
    }

    pub fn snapshot(&self) -> MetricsReport {
        let guard = self.inner.lock().expect("metrics mutex poisoned");
        let mut tools = BTreeMap::new();
        let mut total_calls = 0u64;
        let mut total_errors = 0u64;
        for (name, acc) in guard.iter() {
            total_calls += acc.calls;
            total_errors += acc.errors;
            tools.insert(name.clone(), acc.snapshot());
        }

        MetricsReport {
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
            total_calls,
            total_errors,
            tools,
        }
    }
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 * pct).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
