use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;

use mcp_filesystem_rs::metrics::MetricsRegistry;
use mcp_filesystem_rs::sandbox::{RootConfig, Sandbox};
use mcp_filesystem_rs::server::McpServer;
use mcp_filesystem_rs::transport::StdioTransport;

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

    /// Maximum bytes allowed per full file read (default: 10 MiB)
    #[arg(long = "max-read-bytes", default_value_t = Sandbox::DEFAULT_MAX_READ_BYTES)]
    max_read_bytes: u64,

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

    if configs.is_empty() {
        eprintln!(
            "Usage: mcp-filesystem-rs [OPTIONS] <ALLOWED_DIR>...\nError: provide at least one allowed directory."
        );
        return ExitCode::from(2);
    }

    let sandbox = match Sandbox::new(configs, cli.read_only, Some(cli.max_read_bytes)) {
        Ok(sb) => Arc::new(sb.with_fsync_writes(cli.fsync)),
        Err(err) => {
            eprintln!("Failed to initialize sandbox: {}", err);
            return ExitCode::from(1);
        }
    };

    let metrics = Arc::new(MetricsRegistry::new(cli.metrics_stderr));
    let server = McpServer::new(sandbox, metrics);

    if let Err(err) = server.run(StdioTransport::new()) {
        eprintln!("Server transport error: {}", err);
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}
