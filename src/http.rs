use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::server::{ConcurrencyLimiter, McpServer};

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 3001;
pub const MCP_PATH: &str = "/mcp";
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024; // 32 MiB

/// Handle to a running Streamable HTTP MCP server (useful for embedding and tests).
pub struct HttpServerHandle {
    pub addr: SocketAddr,
    pub url: String,
    shutdown: Arc<AtomicBool>,
    limiter: Arc<ConcurrencyLimiter>,
    join: Option<thread::JoinHandle<()>>,
}

impl HttpServerHandle {
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Unblock accept() on loopback
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        let _ = self.limiter.wait_idle(Duration::from_secs(5));
    }
}

impl Drop for HttpServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        let _ = self.limiter.wait_idle(Duration::from_secs(5));
    }
}

/// Start a stateless Streamable HTTP MCP server on `host:port` serving `/mcp`.
/// Matches `@modelcontextprotocol/server-filesystem` v2.4.2's HTTP posture:
/// - Loopback by default (`127.0.0.1:3001`)
/// - Localhost `Origin` validation (403 on foreign browser origins)
/// - `404` outside `/mcp`, `405` on `GET`/`DELETE`
pub fn start_http_server(
    server: Arc<McpServer>,
    host: &str,
    port: u16,
) -> io::Result<HttpServerHandle> {
    let bind_addr = format_bind_addr(host, port);
    let listener = TcpListener::bind(&bind_addr)?;
    let local_addr = listener.local_addr()?;
    let url = format_endpoint_url(&local_addr);
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);

    let limiter = Arc::clone(server.limiter());
    let join = thread::spawn(move || {
        for stream_res in listener.incoming() {
            if shutdown_loop.load(Ordering::Acquire) {
                break;
            }
            let Ok(stream) = stream_res else {
                continue;
            };
            let srv = Arc::clone(&server);
            let permit = srv.limiter().acquire();
            thread::spawn(move || {
                let _permit = permit;
                let _ = handle_connection(stream, &srv);
            });
        }
    });

    Ok(HttpServerHandle {
        addr: local_addr,
        url,
        shutdown,
        limiter,
        join: Some(join),
    })
}

/// Run the Streamable HTTP server in the foreground until interrupted.
pub fn serve_http_blocking(server: Arc<McpServer>, host: &str, port: u16) -> io::Result<()> {
    serve_http_with_shutdown(server, host, port, || false)
}

/// Run the Streamable HTTP server in the foreground until `should_stop()` returns `true`,
/// then drain in-flight requests cleanly for up to 10 seconds before returning.
pub fn serve_http_with_shutdown<F>(
    server: Arc<McpServer>,
    host: &str,
    port: u16,
    should_stop: F,
) -> io::Result<()>
where
    F: Fn() -> bool,
{
    let bind_addr = format_bind_addr(host, port);
    let listener = TcpListener::bind(&bind_addr)?;
    listener.set_nonblocking(true)?;
    let local_addr = listener.local_addr()?;
    eprintln!(
        "mcp-filesystem-rs Streamable HTTP listening on {}",
        format_endpoint_url(&local_addr)
    );

    loop {
        if should_stop() {
            eprintln!("mcp-filesystem-rs received shutdown signal; draining in-flight requests...");
            let _ = server.limiter().wait_idle(Duration::from_secs(10));
            return Ok(());
        }

        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let srv = Arc::clone(&server);
                let permit = srv.limiter().acquire();
                thread::spawn(move || {
                    let _permit = permit;
                    let _ = handle_connection(stream, &srv);
                });
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn format_bind_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

fn format_endpoint_url(addr: &SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("http://{}:{}{}", v4.ip(), v4.port(), MCP_PATH),
        SocketAddr::V6(v6) => format!("http://[{}]:{}{}", v6.ip(), v6.port(), MCP_PATH),
    }
}

struct HttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn handle_connection(mut stream: TcpStream, server: &McpServer) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let req = match read_http_request(&stream) {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(()),
        Err(err) => {
            write_http_response(
                &mut stream,
                400,
                "Bad Request",
                "text/plain",
                &[],
                format!("Bad Request: {}", err).as_bytes(),
            )?;
            return Ok(());
        }
    };

    let path = req.target.split('?').next().unwrap_or("");
    if path != MCP_PATH {
        write_http_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain",
            &[],
            b"Not Found",
        )?;
        return Ok(());
    }

    // Validate Origin header against localhost policy
    let origin_header = req.headers.get("origin").cloned();
    if let Some(ref origin) = origin_header
        && !is_allowed_localhost_origin(origin)
    {
        write_http_response(
            &mut stream,
            403,
            "Forbidden",
            "text/plain",
            &[],
            b"Forbidden: non-localhost Origin",
        )?;
        return Ok(());
    }

    let mut extra_headers: Vec<(String, String)> = Vec::new();
    if let Some(ref origin) = origin_header {
        extra_headers.push(("Access-Control-Allow-Origin".to_string(), origin.clone()));
        extra_headers.push(("Vary".to_string(), "Origin".to_string()));
    }

    match req.method.as_str() {
        "OPTIONS" => {
            extra_headers.push((
                "Access-Control-Allow-Methods".to_string(),
                "POST, OPTIONS".to_string(),
            ));
            extra_headers.push((
                "Access-Control-Allow-Headers".to_string(),
                "Content-Type, Accept, MCP-Protocol-Version".to_string(),
            ));
            write_http_response(
                &mut stream,
                204,
                "No Content",
                "text/plain",
                &extra_headers,
                b"",
            )?;
        }
        "GET" | "DELETE" => {
            extra_headers.push(("Allow".to_string(), "POST, OPTIONS".to_string()));
            write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain",
                &extra_headers,
                b"Method Not Allowed",
            )?;
        }
        "POST" => {
            let parsed: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    let body = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": { "code": -32700, "message": format!("Parse error: {}", err) }
                    })
                    .to_string();
                    write_http_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        "application/json",
                        &extra_headers,
                        body.as_bytes(),
                    )?;
                    return Ok(());
                }
            };

            match parsed {
                Value::Array(items) => {
                    let mut responses = Vec::new();
                    for item in items {
                        if let Some(resp) = server.handle_stateless_value(item) {
                            responses.push(resp);
                        }
                    }
                    if responses.is_empty() {
                        write_http_response(
                            &mut stream,
                            202,
                            "Accepted",
                            "text/plain",
                            &extra_headers,
                            b"",
                        )?;
                    } else {
                        let body = serde_json::to_string(&responses).unwrap_or_default();
                        write_http_response(
                            &mut stream,
                            200,
                            "OK",
                            "application/json",
                            &extra_headers,
                            body.as_bytes(),
                        )?;
                    }
                }
                single => match server.handle_stateless_value(single) {
                    Some(resp) => {
                        let body = serde_json::to_string(&resp).unwrap_or_default();
                        write_http_response(
                            &mut stream,
                            200,
                            "OK",
                            "application/json",
                            &extra_headers,
                            body.as_bytes(),
                        )?;
                    }
                    None => {
                        write_http_response(
                            &mut stream,
                            202,
                            "Accepted",
                            "text/plain",
                            &extra_headers,
                            b"",
                        )?;
                    }
                },
            }
        }
        _ => {
            extra_headers.push(("Allow".to_string(), "POST, OPTIONS".to_string()));
            write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain",
                &extra_headers,
                b"Method Not Allowed",
            )?;
        }
    }

    Ok(())
}

fn read_http_request(stream: &TcpStream) -> io::Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }

    let mut parts = request_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing HTTP method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing HTTP target"))?
        .to_string();

    let mut headers = HashMap::new();
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    let body = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(cl_str) = headers.get("content-length") {
        let len: usize = cl_str
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid Content-Length"))?;
        if len > MAX_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Request body exceeds limit",
            ));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        target,
        headers,
        body,
    }))
}

fn read_chunked_body(reader: &mut BufReader<&TcpStream>) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let size_hex = line.trim().split(';').next().unwrap_or("");
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid chunk size"))?;
        if chunk_size == 0 {
            // Read trailing CRLF
            line.clear();
            let _ = reader.read_line(&mut line);
            break;
        }
        if body.len() + chunk_size > MAX_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Chunked body exceeds limit",
            ));
        }
        let start = body.len();
        body.resize(start + chunk_size, 0);
        reader.read_exact(&mut body[start..])?;
        // Consume CRLF after chunk data
        line.clear();
        let _ = reader.read_line(&mut line);
    }
    Ok(body)
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{}: {}\r\n", k, v));
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Permit browser `Origin` headers only from loopback (`localhost`, `127.0.0.1`, `[::1]`).
pub fn is_allowed_localhost_origin(origin: &str) -> bool {
    let rest = if let Some(r) = origin.strip_prefix("http://") {
        r
    } else if let Some(r) = origin.strip_prefix("https://") {
        r
    } else {
        return false;
    };

    if rest.contains('/') || rest.contains('@') {
        return false;
    }

    if let Some(after_v6) = rest.strip_prefix("[::1]") {
        return after_v6.is_empty() || is_valid_port_suffix(after_v6);
    }

    let (host, port_part) = match rest.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };

    let host_ok = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1";
    if !host_ok {
        return false;
    }
    match port_part {
        None => true,
        Some(p) => !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()),
    }
}

fn is_valid_port_suffix(s: &str) -> bool {
    match s.strip_prefix(':') {
        Some(p) => !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}
