use std::io::Read;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use crate::error::FsError;
use crate::protocol::JsonRpcResponse;
use crate::sandbox::{Sandbox, map_cap_io_err, parse_file_uri};

pub const FILE_RESOURCE_TEMPLATE: &str = "file://{+path}";

/// JSON-RPC error code for MCP Resource Not Found (`-32002`).
pub const RESOURCE_NOT_FOUND_CODE: i64 = -32002;

pub fn list_resource_templates() -> Value {
    json!({
        "resourceTemplates": [
            {
                "uriTemplate": FILE_RESOURCE_TEMPLATE,
                "name": "file",
                "title": "File",
                "description": "Read a file inside the allowed directories"
            }
        ]
    })
}

pub fn list_resources() -> Value {
    json!({ "resources": [] })
}

fn resource_not_found(id: Value, uri: &str, message: impl Into<String>) -> JsonRpcResponse {
    JsonRpcResponse::err_with_data(id, RESOURCE_NOT_FOUND_CODE, message, json!({ "uri": uri }))
}

pub fn handle_read_resource(
    sandbox: &Sandbox,
    id: Value,
    params: Option<&Value>,
) -> JsonRpcResponse {
    let Some(uri) = params.and_then(|p| p.get("uri")).and_then(|v| v.as_str()) else {
        return JsonRpcResponse::err(id, -32602, "Missing required parameter 'uri'");
    };

    if !uri.starts_with("file://") {
        return JsonRpcResponse::err(
            id,
            -32602,
            format!("Unsupported resource URI scheme: {}", uri),
        );
    }

    let Some(path_buf) = parse_file_uri(uri) else {
        return JsonRpcResponse::err(
            id,
            -32602,
            format!("Invalid file URI (remote host not supported): {}", uri),
        );
    };
    let path_str = path_buf.to_string_lossy().into_owned();

    let resolved = match sandbox.resolve(&path_str) {
        Ok(r) => r,
        Err(FsError::AccessDenied(msg)) => return JsonRpcResponse::err(id, -32602, msg),
        Err(FsError::BrokenSymlink(p)) => {
            return resource_not_found(
                id,
                uri,
                format!("Resource not found (broken symlink): {}", p),
            );
        }
        Err(FsError::NotFound(msg)) => return resource_not_found(id, uri, msg),
        Err(FsError::PosixIo(msg)) if msg.starts_with("ENOTDIR:") => {
            return resource_not_found(id, uri, msg);
        }
        Err(err) => return JsonRpcResponse::err(id, -32603, err.to_string()),
    };

    // Stat before open so we never block on FIFOs and distinguish missing vs directory
    let meta = match resolved.root.dir.symlink_metadata(resolved.cap_path()) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return resource_not_found(id, uri, format!("Resource not found: {}", uri));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
            return resource_not_found(id, uri, format!("Resource not found: {}", uri));
        }
        Err(e) => {
            let mapped = map_cap_io_err(e, "lstat", &resolved.abs_path.to_string_lossy());
            return JsonRpcResponse::err(id, -32603, mapped.to_string());
        }
    };

    if meta.is_dir() {
        return resource_not_found(
            id,
            uri,
            format!("Resource is a directory, not a file: {}", uri),
        );
    }
    if !meta.is_file() {
        return JsonRpcResponse::err(
            id,
            -32603,
            format!(
                "Refusing to read non-regular file: {}",
                resolved.abs_path.display()
            ),
        );
    }
    if meta.len() > sandbox.max_read_bytes() {
        return JsonRpcResponse::err(
            id,
            -32603,
            format!(
                "File '{}' exceeds max_read_bytes ({})",
                uri,
                sandbox.max_read_bytes()
            ),
        );
    }

    let mut file = match resolved.root.dir.open(resolved.cap_path()) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return resource_not_found(id, uri, format!("Resource not found: {}", uri));
        }
        Err(e) => {
            let mapped = map_cap_io_err(e, "open", &resolved.abs_path.to_string_lossy());
            return JsonRpcResponse::err(id, -32603, mapped.to_string());
        }
    };

    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if let Err(e) = file.read_to_end(&mut bytes) {
        return JsonRpcResponse::err(id, -32603, e.to_string());
    }

    let content = build_resource_content(uri, &resolved.abs_path, &bytes);
    JsonRpcResponse::ok(id, json!({ "contents": [content] }))
}

fn build_resource_content(uri: &str, file_path: &Path, bytes: &[u8]) -> Value {
    let known = mime_by_extension(file_path);
    if (known.is_none() || known.map(is_textual_mime).unwrap_or(false))
        && !bytes.contains(&0)
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        return json!({
            "uri": uri,
            "mimeType": known.unwrap_or("text/plain"),
            "text": text
        });
    }

    json!({
        "uri": uri,
        "mimeType": known.unwrap_or("application/octet-stream"),
        "blob": BASE64.encode(bytes)
    })
}

fn is_textual_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json" | "application/xml" | "application/yaml" | "image/svg+xml"
        )
}

fn mime_by_extension(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())?;

    match ext.as_str() {
        "txt" => Some("text/plain"),
        "md" => Some("text/markdown"),
        "csv" => Some("text/csv"),
        "html" | "htm" => Some("text/html"),
        "css" => Some("text/css"),
        "js" | "mjs" => Some("text/javascript"),
        "ts" => Some("text/typescript"),
        "json" => Some("application/json"),
        "xml" => Some("application/xml"),
        "yaml" | "yml" => Some("application/yaml"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "ogg" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        "mp4" => Some("video/mp4"),
        "pdf" => Some("application/pdf"),
        "zip" => Some("application/zip"),
        "gz" => Some("application/gzip"),
        _ => None,
    }
}
