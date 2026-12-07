use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Parser, ValueEnum};

use mcp_filesystem_rs::http::{DEFAULT_HOST, DEFAULT_PORT, serve_http_with_shutdown};
use mcp_filesystem_rs::metrics::MetricsRegistry;
use mcp_filesystem_rs::sandbox::{RootConfig, Sandbox};
use mcp_filesystem_rs::server::McpServer;
use mcp_filesystem_rs::transport::StdioTransport;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: i32) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

#[cfg(unix)]
fn install_signal_handlers() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(SIGINT, handle_shutdown_signal);
        signal(SIGTERM, handle_shutdown_signal);
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TransportMode {
    Stdio,
    #[value(name = "streamable-http")]
    StreamableHttp,
}

#[derive(Debug, Parser)]
#[command(
    name = "mcp-filesystem-rs",
    version,
    about = "Capability-sandboxed, high-performance Rust Filesystem MCP server"
)]
struct Cli {
    /// Allowed directories exposed to the MCP client (read-write unless --read-only is set)
    #[arg(value_name = "DIR")]
    allowed_dirs: Vec<PathBuf>,

    /// Additional directories exposed strictly in read-only mode
    #[arg(long = "read-only-dir", value_name = "DIR")]
    read_only_dirs: Vec<PathBuf>,

    /// Disable all mutating operations globally across every root directory
    #[arg(long = "read-only")]
    read_only: bool,

    /// Confine dynamic client MCP Roots to subdirectories of the command-line allowed directories
    #[arg(long = "confine-roots")]
    confine_roots: bool,

    /// Transport mode: stdio (default) or streamable-http
    #[arg(long = "transport", value_enum, default_value_t = TransportMode::Stdio)]
    transport: TransportMode,

    /// Bind host for streamable-http (falls back to HOST env var, then 127.0.0.1)
    #[arg(long = "host")]
    host: Option<String>,

    /// Bind port for streamable-http (falls back to PORT env var, then 3001)
    #[arg(long = "port")]
    port: Option<u16>,

    /// Maximum bytes allowed per full file read (default: 10 MiB)
    #[arg(long = "max-read-bytes", default_value_t = Sandbox::DEFAULT_MAX_READ_BYTES)]
    max_read_bytes: u64,

    /// Maximum concurrent in-flight tool calls or HTTP connections (default: 64)
    #[arg(long = "max-concurrency", default_value_t = McpServer::DEFAULT_MAX_CONCURRENCY)]
    max_concurrency: usize,

    /// Emit structured JSON latency metrics for every tool call to stderr
    #[arg(long = "metrics-stderr")]
    metrics_stderr: bool,

    /// Call fsync (sync_data) before atomic rename on every write/edit for strict crash durability
    #[arg(long = "fsync")]
    fsync: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let mut configs = Vec::new();
    for dir in cli.allowed_dirs {
        configs.push(RootConfig {
            path: dir,
            read_only: cli.read_only,
        });
    }
    for dir in cli.read_only_dirs {
        configs.push(RootConfig {
            path: dir,
            read_only: true,
        });
    }

    if configs.is_empty() && cli.transport == TransportMode::StreamableHttp {
        eprintln!(
            "Error: --transport streamable-http requires at least one allowed directory argument."
        );
        return ExitCode::from(2);
    }

    let sandbox = match Sandbox::new(configs, cli.read_only, Some(cli.max_read_bytes)) {
        Ok(sb) => Arc::new(
            sb.with_fsync_writes(cli.fsync)
                .with_confine_roots(cli.confine_roots),
        ),
        Err(err) => {
            eprintln!("Failed to initialize sandbox: {}", err);
            return ExitCode::from(1);
        }
    };

    let metrics = Arc::new(MetricsRegistry::new(cli.metrics_stderr));
    let server = Arc::new(McpServer::with_max_concurrency(
        sandbox,
        metrics,
        cli.max_concurrency,
    ));

    match cli.transport {
        TransportMode::Stdio => {
            if let Err(err) = server.run(StdioTransport::new()) {
                eprintln!("Server transport error: {}", err);
                return ExitCode::from(1);
            }
        }
        TransportMode::StreamableHttp => {
            let host = cli
                .host
                .or_else(|| std::env::var("HOST").ok().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| DEFAULT_HOST.to_string());
            let port = match cli.port {
                Some(p) => p,
                None => match std::env::var("PORT") {
                    Ok(raw) if !raw.is_empty() => match raw.parse::<u16>() {
                        Ok(p) => p,
                        Err(_) => {
                            eprintln!("Invalid PORT '{}': expected integer 0..=65535", raw);
                            return ExitCode::from(2);
                        }
                    },
                    _ => DEFAULT_PORT,
                },
            };

            install_signal_handlers();
            if let Err(err) = serve_http_with_shutdown(server, &host, port, shutdown_requested) {
                eprintln!("HTTP server error: {}", err);
                return ExitCode::from(1);
            }
        }
    }

    ExitCode::SUCCESS
}
